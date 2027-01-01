//! Handwritten recursive-descent parser for the IRIS DSL.
//!
//! The parser consumes a flat `&[Spanned<Token>]` produced by the lexer and
//! builds an `AstModule`. It reports errors with source spans for diagnostics.
//!
//! Grammar (informal):
//! ```text
//! module      := (def_def | record_def | model_def)*
//! model_def   := "model" IDENT "{" model_body "}"
//! model_body  := model_input* layer_def* model_output+
//! model_input := "input" IDENT ":" type
//! layer_def   := "layer" IDENT IDENT layer_params?
//! layer_params := "(" (layer_param ("," layer_param)*)? ")"
//! layer_param := IDENT "=" primary
//! model_output := "output" IDENT
//! def_def  := "def" IDENT "(" params ")" "->" type block
//! params   := (param ("," param)*)?
//! param    := IDENT ":" type
//! type     := scalar_type | tensor_type | named_type
//! scalar   := "f32" | "f64" | "i32" | "i64" | "bool"
//! tensor   := "tensor" "<" scalar "," "[" dims "]" ">"
//! dims     := (dim ("," dim)*)?
//! dim      := INT_LIT | IDENT
//! block    := "{" stmt* expr? "}"
//! stmt     := "val" IDENT [":" type] "=" expr ";"
//!           | expr ";"
//! expr     := add_expr ("to" type)?
//! add_expr := mul_expr (("+" | "-") mul_expr)*
//! mul_expr := cmp_expr (("*" | "/") cmp_expr)*
//! cmp_expr := primary (("==" | "!=" | "<" | "<=" | ">" | ">=") primary)*
//! primary  := IDENT [ "(" args ")" ]
//!           | INT_LIT | FLOAT_LIT | BOOL_LIT | STRING_LIT
//!           | "(" expr ")"
//!           | "if" expr block ("else" block)?
//!           | block
//! ```

use crate::error::ParseError;
use crate::ir::instr::BinOp;
use crate::parser::ast::{
    AstAssocTypeDecl, AstAttribute, AstBinOp, AstBlock, AstBring, AstConst, AstDim, AstEffectDef,
    AstEffectOperation, AstEnumDef, AstEnumVariant, AstExpr, AstFieldDef, AstFunction,
    AstGenericParam, AstHandlerArm, AstImplDef, AstLayer, AstLayerParam, AstMacroDef, AstModel,
    AstModelInput, AstModelOutput, AstModule, AstModuleDef, AstParam, AstScalarKind, AstStateVar,
    AstStmt, AstStructDef, AstTraitDef, AstTraitMethod, AstType, AstTypeAlias, AstUnaryOp,
    AstWhenArm, AstWhenPattern, BringPath, Ident, SelectArm, Variance,
};

type ParsedCallArgs = (Vec<AstExpr>, Vec<(String, AstExpr)>);
type StructLitBody = (
    Vec<(String, AstExpr)>,
    Vec<Span>,
    Option<Box<AstExpr>>,
    Span,
);
use crate::parser::hints::END_OF_STATEMENT;
use crate::parser::lexer::{Span, Spanned, Token};

#[path = "patterns.rs"]
mod patterns;
pub(crate) use patterns::names_a_value;

/// Maximum recursion depth allowed during parsing (expressions, blocks, types, patterns).
/// Prevents stack overflow crashes when parsing deeply nested code (e.g. during fuzzing).
const MAX_PARSER_DEPTH: usize = 32;

/// The local a call of a call's result is bound to: `f(1)(2)` is
/// `{ val __callee_N = f(1); __callee_N(2) }` (see `parse_postfix_call`).
/// Diagnostics about such a callee describe the value, not this name.
pub(crate) const POSTFIX_CALLEE_PREFIX: &str = "__callee_";

/// Words that introduce one construct each and are ordinary names everywhere
/// else: `record Name {` and `model Name {` at item level, `loop {`,
/// `spawn {`, `par for`, `defer <expr>`, `yield <expr>`, `select {` at the
/// start of a statement, `x to T` and `.. by n` after an expression. As
/// reserved words they turned up as compile errors in ordinary programs
/// (a variable called `record`, `model`, `to` or `select`).
fn soft_keyword_name(tok: &Token) -> Option<&'static str> {
    Some(match tok {
        Token::Record => "record",
        Token::Model => "model",
        Token::Mod => "mod",
        Token::Effect => "effect",
        Token::Loop => "loop",
        Token::Spawn => "spawn",
        Token::Par => "par",
        Token::Defer => "defer",
        Token::Yield => "yield",
        Token::Select => "select",
        Token::To => "to",
        Token::By => "by",
        _ => return None,
    })
}

/// Keywords that read like nouns, and so get chosen as names (`val choice =
/// ...`, `p.type`). None can start an expression, so where a name or an
/// expression is expected one of them is a name the user wanted.
fn reserved_noun(tok: &Token) -> Option<&'static str> {
    Some(match tok {
        Token::Choice => "choice",
        Token::Type => "type",
        Token::Trait => "trait",
        Token::Impl => "impl",
        Token::Match => "match",
        Token::Const => "const",
        Token::Extern => "extern",
        _ => return None,
    })
}

/// A keyword used as a name: one error at that use, with the fix, after
/// which parsing continues as if it were the name -- rather than a cascade of
/// "expected identifier" errors from the recovery.
fn keyword_as_name(word: &str, span: Span) -> ParseError {
    ParseError::rich(
        "E0005",
        crate::diagnostics::Diagnostic::error(format!(
            "`{word}` is a keyword, so it cannot be used as a name"
        ))
        .with_primary_span(span.start.0, span.end.0, None)
        .with_fix(crate::diagnostics::Fix::replace(
            format!("rename it `{word}_`"),
            span.start.0,
            span.end.0,
            format!("{word}_"),
        )),
    )
}

/// Whether a token after a word at the start of a statement shows the word is
/// a name being used (`defer = 2`, `yield.count`, `loop + 1`) rather than the
/// keyword taking an expression.
fn continues_a_name(tok: &Token) -> bool {
    matches!(
        tok,
        Token::Eq
            | Token::PlusEq
            | Token::MinusEq
            | Token::StarEq
            | Token::SlashEq
            | Token::PercentEq
            | Token::Dot
            | Token::LBracket
            | Token::Semi
            | Token::Comma
            | Token::RParen
            | Token::RBrace
            | Token::Plus
            | Token::Star
            | Token::Slash
            | Token::Percent
            | Token::EqEq
            | Token::NotEq
            | Token::LAngle
            | Token::RAngle
            | Token::LtEq
            | Token::GtEq
            | Token::AmpAmp
            | Token::PipePipe
            | Token::Question
            | Token::QuestionQuestion
            | Token::To
            | Token::Eof
    )
}

/// Where the tokens came from: a file's display name, its (preprocessed)
/// text, and the offset its spans were shifted by. Lets `assert(cond)` say
/// which assert failed.
struct SourceContext<'t> {
    file: String,
    text: &'t str,
    base: u32,
}

pub struct Parser<'t> {
    tokens: &'t [Spanned<Token>],
    pos: usize,
    source: Option<SourceContext<'t>>,
    /// Accumulated parse errors (for recovery mode).
    errors: Vec<ParseError>,
    /// Maximum number of errors before aborting.
    max_errors: usize,
    /// Current recursion depth.
    depth: usize,
    /// Nesting depth of `(...)` / `[...]` expression groups (reset inside `{ ... }` blocks).
    expr_group_depth: usize,
    /// Where the expression starts that a block comes after, as the condition
    /// of an `if`, while that is parsed.
    head: Option<usize>,
    /// Next stable scope id for a parsed `{ ... }` block. `0` is reserved for
    /// compiler-synthesized blocks that have no source-level scope.
    next_block_scope_id: u32,
    /// Patterns written inside payload patterns.
    nested: super::nested_patterns::NestedPatterns,
}

pub(super) fn skip_balanced_tokens(
    tokens: &[Spanned<Token>],
    mut idx: usize,
    open: &Token,
    close: &Token,
) -> Option<usize> {
    if !tokens.get(idx).is_some_and(|s| &s.node == open) {
        return None;
    }
    idx += 1;
    let mut depth = 1usize;
    while idx < tokens.len() && depth > 0 {
        let node = &tokens[idx].node;
        if node == open {
            depth += 1;
        } else if node == close {
            depth -= 1;
        }
        idx += 1;
    }
    (depth == 0).then_some(idx)
}

/// Previous non-doc-comment token immediately before `pos`, if any.
fn prev_non_doc_tok(tokens: &[Spanned<Token>], pos: usize) -> Option<&Token> {
    tokens
        .get(..pos)?
        .iter()
        .rev()
        .map(|s| &s.node)
        .find(|tok| !matches!(tok, Token::DocComment(_)))
}

/// Returns true when `pos` sits at `*<lvalue> <assign-op>` on a new line, so `*` begins
/// a dereference assignment statement rather than multiplying the previous line.
fn looks_like_deref_assign_at(tokens: &[Spanned<Token>], pos: usize) -> bool {
    let mut idx = pos;
    while matches!(tokens.get(idx).map(|s| &s.node), Some(Token::Star)) {
        idx += 1;
    }
    if idx == pos {
        return false;
    }
    match tokens.get(idx).map(|s| &s.node) {
        Some(Token::Ident(_)) => idx += 1,
        Some(Token::LParen) => {
            let Some(next) = skip_balanced_tokens(tokens, idx, &Token::LParen, &Token::RParen)
            else {
                return false;
            };
            idx = next;
        }
        _ => return false,
    }
    while let Some(spanned) = tokens.get(idx) {
        if spanned.newline_before {
            break;
        }
        match &spanned.node {
            Token::Dot => {
                idx += 1;
                if matches!(
                    tokens.get(idx).map(|s| &s.node),
                    Some(Token::Ident(_) | Token::IntLit(_))
                ) {
                    idx += 1;
                } else {
                    return false;
                }
            }
            Token::LBracket => {
                let Some(next) =
                    skip_balanced_tokens(tokens, idx, &Token::LBracket, &Token::RBracket)
                else {
                    return false;
                };
                idx = next;
            }
            _ => break,
        }
    }
    tokens.get(idx).is_some_and(|s| {
        !s.newline_before
            && matches!(
                s.node,
                Token::Eq
                    | Token::PlusEq
                    | Token::MinusEq
                    | Token::StarEq
                    | Token::SlashEq
                    | Token::PercentEq
            )
    })
}

/// Returns true when a newline-leading `*` or `-` outside grouping delimiters should end
/// the current outer expression rather than continue it as a binary operator.
pub(crate) fn stops_before_line_start_op(
    tokens: &[Spanned<Token>],
    pos: usize,
    expr_group_depth: usize,
    op: &Token,
) -> bool {
    let at_line_start = tokens.get(pos).is_some_and(|t| t.newline_before);
    if expr_group_depth > 0 || !at_line_start {
        return false;
    }
    if matches!(prev_non_doc_tok(tokens, pos), Some(Token::RBrace))
        && matches!(op, Token::Star | Token::Minus)
    {
        return true;
    }
    matches!(op, Token::Star) && looks_like_deref_assign_at(tokens, pos)
}

/// Whether the `{ }` at `pos` is the block that the expression from `head` on
/// stands in front of, as in `if done { }`, and not a record with its default
/// values. After such a record comes the block, or more of the expression.
pub(crate) fn is_empty_block(tokens: &[Spanned<Token>], head: Option<usize>, pos: usize) -> bool {
    let Some(before) = head.and_then(|head| tokens.get(head..pos)) else {
        return false;
    };
    let depth: i32 = before
        .iter()
        .map(|t| match t.node {
            Token::LParen | Token::LBracket | Token::LBrace => 1,
            Token::RParen | Token::RBracket | Token::RBrace => -1,
            _ => 0,
        })
        .sum();
    let goes_on = tokens.get(pos + 2).is_some_and(|t| {
        !t.newline_before
            && matches!(
                t.node,
                Token::LBrace
                    | Token::Dot
                    | Token::Question
                    | Token::EqEq
                    | Token::NotEq
                    | Token::LtGt
                    | Token::AmpAmp
                    | Token::PipePipe
                    | Token::Plus
                    | Token::Minus
                    | Token::Star
                    | Token::Slash
            )
    });
    depth == 0 && !goes_on
}

impl<'t> Parser<'t> {
    pub fn new(tokens: &'t [Spanned<Token>]) -> Self {
        Self {
            tokens,
            pos: 0,
            source: None,
            errors: Vec::new(),
            max_errors: 50,
            depth: 0,
            expr_group_depth: 0,
            head: None,
            next_block_scope_id: 1,
            nested: Default::default(),
        }
    }

    /// Allocate the next stable source-level block scope id.
    fn fresh_block_scope_id(&mut self) -> u32 {
        let id = self.next_block_scope_id;
        self.next_block_scope_id = self.next_block_scope_id.saturating_add(1);
        id
    }

    /// Whether a line break comes before the current token.
    fn at_line_start(&self) -> bool {
        self.tokens.get(self.pos).is_some_and(|t| t.newline_before)
    }

    /// Evaluates `f` inside `(...)` or `[...]` expression grouping delimiters.
    fn with_expr_group<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.expr_group_depth += 1;
        let res = f(self);
        self.expr_group_depth -= 1;
        res
    }

    /// Evaluates `f` at statement scope (`expr_group_depth = 0`) for `{ ... }` blocks.
    fn with_stmt_scope<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let prev = self.expr_group_depth;
        self.expr_group_depth = 0;
        let res = f(self);
        self.expr_group_depth = prev;
        res
    }

    /// Returns true when a newline-leading `*` or `-` outside grouping delimiters should end
    /// the current outer expression rather than continue it as a binary operator.
    fn stops_before_line_start_op(&self, op: &Token) -> bool {
        stops_before_line_start_op(self.tokens, self.pos, self.expr_group_depth, op)
    }

    /// Look past one or more `@attr(...)` annotations to see whether `extern` follows.
    fn attrs_precede_extern(&self) -> bool {
        let mut idx = self.pos;
        while matches!(self.tokens.get(idx).map(|s| &s.node), Some(Token::At)) {
            idx += 1; // '@'
            if idx >= self.tokens.len() {
                return false;
            }
            idx += 1; // attr name
            if matches!(self.tokens.get(idx).map(|s| &s.node), Some(Token::LParen)) {
                let mut depth = 1usize;
                idx += 1;
                while idx < self.tokens.len() && depth > 0 {
                    match &self.tokens[idx].node {
                        Token::LParen => depth += 1,
                        Token::RParen => depth -= 1,
                        _ => {}
                    }
                    idx += 1;
                }
            }
        }
        matches!(self.tokens.get(idx).map(|s| &s.node), Some(Token::Extern))
    }

    /// Parse with the file's name and text known: each one-argument
    /// `assert(cond)` then carries a message naming its condition and
    /// position, `a == 2 at tests/check.iris:4:5`, on both backends. A failing
    /// assert used to say only "assertion failed": natively with no position
    /// at all, interpreted at the call site of an inlined function.
    pub fn with_source(mut self, file: String, text: &'t str, base: u32) -> Self {
        self.source = Some(SourceContext { file, text, base });
        self
    }

    /// The message `with_source` gives `assert(cond)`, if a source is known.
    fn assert_location(&self, assert_span: Span, cond: &AstExpr) -> Option<String> {
        let ctx = self.source.as_ref()?;
        let at = assert_span.start.0.checked_sub(ctx.base)? as usize;
        let cond_span = cond.span();
        let from = cond_span.start.0.checked_sub(ctx.base)? as usize;
        let to = cond_span.end.0.checked_sub(ctx.base)? as usize;
        let before = ctx.text.get(..at)?;
        let line = before.matches('\n').count() + 1;
        let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
        let mut text: String = ctx
            .text
            .get(from..to)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.chars().count() > 100 {
            text = text.chars().take(97).collect::<String>() + "...";
        }
        Some(format!("{text} at {}:{line}:{col}", ctx.file))
    }

    /// Return all accumulated errors (empty if parsing succeeded).
    pub fn errors(&self) -> &[ParseError] {
        &self.errors
    }

    /// Parse the module with error recovery. Returns a partial AST and any
    /// accumulated errors. When `errors` is non-empty the AST may be
    /// incomplete but will still contain all successfully-parsed items.
    pub fn parse_module_recovering(&mut self) -> (AstModule, Vec<ParseError>) {
        let module = self.parse_module_inner();
        let errors = std::mem::take(&mut self.errors);
        (module, errors)
    }

    // -----------------------------------------------------------------------
    // Synchronization (error recovery)
    // -----------------------------------------------------------------------

    /// Skip tokens until we reach a token that can start a new top-level
    /// declaration (or EOF). This is the primary recovery point.
    fn synchronize(&mut self) {
        while !self.at_eof() {
            match self.peek_tok() {
                Token::Def
                | Token::DefMacro
                | Token::Record
                | Token::Choice
                | Token::Model
                | Token::Const
                | Token::Type
                | Token::Trait
                | Token::Impl
                | Token::Effect
                | Token::Bring
                | Token::Extern
                | Token::Pub
                | Token::Async
                | Token::At
                | Token::Mod
                | Token::RBrace
                | Token::DocComment(_) => return,
                _ => {
                    self.advance();
                }
            }
        }
    }

    /// `static_assert(..)` as an item of its own.
    fn starts_static_assert(&self) -> bool {
        matches!(self.peek_tok(), Token::Ident(s) if s == "static_assert" || s == "const_assert")
            && matches!(self.peek_next_tok(), Token::LParen)
    }

    /// It becomes a function that nothing calls: an assertion in one is
    /// checked all the same.
    fn parse_static_assert(&mut self) -> Result<AstFunction, ParseError> {
        let at = self.current_span().start.0;
        let call = self.parse_expr()?;
        if matches!(self.peek_tok(), Token::Semi) {
            self.advance();
        }
        Ok(AstFunction::giving(
            format!("__static_assert_at_{at}"),
            AstType::Named("unit".to_owned(), Span::at(at)),
            call,
        ))
    }

    fn starts_copy_record(&self) -> bool {
        matches!(self.peek_tok(), Token::Ident(s) if s == "copy")
            && matches!(self.peek_next_tok(), Token::Record)
    }

    /// Record an error and synchronize.
    fn record_error(&mut self, err: ParseError) {
        self.errors.push(err);
        self.synchronize();
    }

    // -----------------------------------------------------------------------
    // Token stream helpers
    // -----------------------------------------------------------------------

    fn peek_tok(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .map(|token| &token.node)
            .unwrap_or(&Token::Eof)
    }

    fn current_span(&self) -> Span {
        self.tokens
            .get(self.pos)
            .map(|token| token.span)
            .unwrap_or_else(|| Span::at(0))
    }

    fn advance(&mut self) -> &Spanned<Token> {
        let t = &self.tokens[self.pos];
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        t
    }

    fn is_handle_stmt_at_pos(&self) -> bool {
        if !matches!(self.peek_tok(), Token::Ident(name) if name == "handle") {
            return false;
        }
        let mut i = self.pos + 1;
        let mut brace_depth = 0i32;
        while i < self.tokens.len() {
            match &self.tokens[i].node {
                Token::LBrace => brace_depth += 1,
                Token::RBrace => {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        return false;
                    }
                }
                Token::With if brace_depth == 0 => return true,
                Token::Semi | Token::Eof if brace_depth == 0 => return false,
                Token::Eq
                | Token::PlusEq
                | Token::MinusEq
                | Token::StarEq
                | Token::SlashEq
                | Token::PercentEq
                    if brace_depth == 0 =>
                {
                    return false
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn expect(&mut self, expected: &Token) -> Result<Span, ParseError> {
        if self.peek_tok() == expected {
            Ok(self.advance().span)
        } else {
            Err(ParseError::UnexpectedToken {
                expected: format!("'{}'", expected),
                found: format!("{}", self.peek_tok()),
                span: self.current_span(),
            })
        }
    }

    fn expect_ident(&mut self) -> Result<Ident, ParseError> {
        match self.peek_tok().clone() {
            Token::Ident(name) => {
                let span = self.advance().span;
                Ok(Ident { name, span })
            }
            tok if soft_keyword_name(&tok).is_some() => {
                let span = self.advance().span;
                Ok(Ident {
                    name: soft_keyword_name(&tok).unwrap_or_default().to_owned(),
                    span,
                })
            }
            tok if reserved_noun(&tok).is_some() => {
                let word = reserved_noun(&tok).unwrap_or_default();
                let span = self.advance().span;
                self.errors.push(keyword_as_name(word, span));
                Ok(Ident {
                    name: word.to_owned(),
                    span,
                })
            }
            _ => Err(ParseError::UnexpectedToken {
                expected: "identifier".to_owned(),
                found: format!("{}", self.peek_tok()),
                span: self.current_span(),
            }),
        }
    }

    /// A name bound by a payload pattern such as `some(x)` or `Op.Bin(k, a, b)`,
    /// or the name given to a pattern written there (`some((a, b))`,
    /// `Op.Bin(Kind.Add, a, _)`).
    fn expect_ident_or_keyword(&mut self) -> Result<Ident, ParseError> {
        let span = self.current_span();
        let name = match self.peek_tok() {
            Token::Ident(s) => s.clone(),
            // Keywords
            Token::Def => "def".to_owned(),
            Token::Val => "val".to_owned(),
            Token::Var => "var".to_owned(),
            Token::Let => "let".to_owned(),
            Token::Return => "return".to_owned(),
            Token::If => "if".to_owned(),
            Token::Else => "else".to_owned(),
            Token::While => "while".to_owned(),
            Token::Loop => "loop".to_owned(),
            Token::Break => "break".to_owned(),
            Token::Continue => "continue".to_owned(),
            Token::Record => "record".to_owned(),
            Token::Bring => "bring".to_owned(),
            Token::When => "when".to_owned(),
            Token::Match => "match".to_owned(),
            Token::Choice => "choice".to_owned(),
            Token::For => "for".to_owned(),
            Token::In => "in".to_owned(),
            Token::Spawn => "spawn".to_owned(),
            Token::Par => "par".to_owned(),
            Token::Async => "async".to_owned(),
            Token::Await => "await".to_owned(),
            Token::Const => "const".to_owned(),
            Token::Select => "select".to_owned(),
            Token::Type => "type".to_owned(),
            Token::Trait => "trait".to_owned(),
            Token::Impl => "impl".to_owned(),
            Token::Pub => "pub".to_owned(),
            Token::Extern => "extern".to_owned(),
            Token::Mod => "mod".to_owned(),
            Token::Model => "model".to_owned(),
            Token::F32 => "f32".to_owned(),
            Token::F64 => "f64".to_owned(),
            Token::I32 => "i32".to_owned(),
            Token::I64 => "i64".to_owned(),
            Token::Bool => "bool".to_owned(),
            Token::Tensor => "tensor".to_owned(),
            Token::Str => "str".to_owned(),
            _ => {
                return Err(ParseError::UnexpectedToken {
                    expected: "identifier or keyword".to_owned(),
                    found: format!("{}", self.peek_tok()),
                    span,
                });
            }
        };
        self.advance();
        Ok(Ident { name, span })
    }

    /// At `spawn`: whether a task body follows, directly (`spawn {`) or after
    /// a group (`spawn(group) {`). Otherwise `spawn` is a name, as in a call
    /// to a function called `spawn`.
    fn spawn_block_follows(&self) -> bool {
        match self.peek_at(1) {
            Token::LBrace => true,
            Token::LParen => {
                let mut depth = 0usize;
                let mut i = 1;
                loop {
                    match self.peek_at(i) {
                        Token::LParen => depth += 1,
                        Token::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                return matches!(self.peek_at(i + 1), Token::LBrace);
                            }
                        }
                        Token::Eof => return false,
                        _ => {}
                    }
                    i += 1;
                }
            }
            _ => false,
        }
    }

    fn peek_next_tok(&self) -> &Token {
        self.peek_at(1)
    }

    fn peek_at(&self, offset: usize) -> &Token {
        let idx = self.pos + offset;
        if idx < self.tokens.len() {
            &self.tokens[idx].node
        } else {
            &Token::Eof
        }
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_tok(), Token::Eof)
    }

    // -----------------------------------------------------------------------
    // Top-level
    // -----------------------------------------------------------------------

    pub fn parse_module(&mut self) -> Result<AstModule, ParseError> {
        let module = self.parse_module_inner();
        // If we accumulated errors, return the first one for backward compat.
        if !self.errors.is_empty() {
            return Err(self.errors.remove(0));
        }
        Ok(module)
    }

    /// Internal: parse the full module, recovering from errors in individual
    /// top-level declarations.
    fn parse_module_inner(&mut self) -> AstModule {
        let mut enums = Vec::new();
        let mut structs = Vec::new();
        let mut functions = Vec::new();
        let mut models = Vec::new();
        let mut consts = Vec::new();
        let mut type_aliases = Vec::new();
        let mut traits = Vec::new();
        let mut impls = Vec::new();
        let mut brings = Vec::new();
        let mut extern_fns = Vec::new();
        let mut effects = Vec::new();
        let mut modules = Vec::new();
        let mut macros = Vec::new();
        let mut state_vars = Vec::new();
        let mut pending_doc: Option<String> = None;
        while !self.at_eof() {
            let iteration_start = self.pos;
            if self.errors.len() >= self.max_errors {
                break;
            }
            // Collect consecutive doc comments, joining with newlines.
            if let Token::DocComment(text) = self.peek_tok().clone() {
                self.advance();
                match &mut pending_doc {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&text);
                    }
                    None => {
                        pending_doc = Some(text);
                    }
                }
                continue;
            }
            match self.peek_tok().clone() {
                Token::Choice => match self.parse_enum_def() {
                    Ok(mut e) => {
                        e.doc_comment = pending_doc.take();
                        enums.push(e);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Record => match self.parse_struct_def() {
                    Ok(mut s) => {
                        s.doc_comment = pending_doc.take();
                        structs.push(s);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Ident(_) if self.starts_copy_record() => match self.parse_struct_def() {
                    Ok(mut s) => {
                        s.doc_comment = pending_doc.take();
                        structs.push(s);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::At if self.attrs_precede_extern() => match self.parse_extern_fn() {
                    Ok(mut f) => {
                        f.doc_comment = pending_doc.take();
                        extern_fns.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Ident(_) if self.starts_static_assert() => {
                    pending_doc.take();
                    match self.parse_static_assert() {
                        Ok(f) => functions.push(f),
                        Err(e) => self.record_error(e),
                    }
                }
                Token::Def | Token::Async | Token::At => match self.parse_fn() {
                    Ok(mut f) => {
                        f.doc_comment = pending_doc.take();
                        functions.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Model => match self.parse_model() {
                    Ok(mut m) => {
                        m.doc_comment = pending_doc.take();
                        models.push(m);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Var => match self.parse_state_var() {
                    Ok(mut v) => {
                        v.doc_comment = pending_doc.take();
                        state_vars.push(v);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Const => {
                    // Check if this is `const def` (function) vs `const NAME = value`
                    if matches!(self.peek_next_tok(), Token::Def) {
                        match self.parse_fn() {
                            Ok(mut f) => {
                                f.doc_comment = pending_doc.take();
                                f.is_const = true;
                                functions.push(f);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        }
                    } else {
                        match self.parse_const_decl() {
                            Ok(mut c) => {
                                c.doc_comment = pending_doc.take();
                                consts.push(c);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        }
                    }
                }
                Token::Type => match self.parse_type_alias() {
                    Ok(mut t) => {
                        t.doc_comment = pending_doc.take();
                        type_aliases.push(t);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Trait => match self.parse_trait_def() {
                    Ok(mut t) => {
                        t.doc_comment = pending_doc.take();
                        traits.push(t);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Impl => match self.parse_impl_def() {
                    Ok(mut i) => {
                        i.doc_comment = pending_doc.take();
                        impls.push(i);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::DefMacro => match self.parse_macro_def() {
                    Ok(mut m) => {
                        m.doc_comment = pending_doc.take();
                        macros.push(m);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Effect => match self.parse_effect_def() {
                    Ok(mut eff) => {
                        eff.doc_comment = pending_doc.take();
                        effects.push(eff);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Bring => {
                    let bring_span = self.current_span();
                    self.advance(); // consume 'bring'
                    let bring = match self.peek_tok().clone() {
                        // bring "path/to/file.iris"
                        Token::StringLit(path) => {
                            self.advance();
                            let items = self.parse_selective_items();
                            Ok(AstBring {
                                path: BringPath::File(path),
                                items,
                                span: bring_span,
                                is_pub: false,
                            })
                        }
                        // bring std.name  OR  bring module_name  OR  bring std.name.{a, b}
                        _ => {
                            match self.expect_ident_or_keyword() {
                                Ok(ident) => {
                                    let name = ident.name;
                                    if name == "std" && matches!(self.peek_tok(), Token::Dot) {
                                        self.advance(); // consume '.'
                                        match self.expect_ident_or_keyword() {
                                            Ok(lib) => {
                                                let items = self.parse_selective_items();
                                                Ok(AstBring {
                                                    path: BringPath::Stdlib(lib.name),
                                                    items,
                                                    span: bring_span.merge(lib.span),
                                                    is_pub: false,
                                                })
                                            }
                                            Err(e) => Err(e),
                                        }
                                    } else {
                                        let items = self.parse_selective_items();
                                        if items.is_some() {
                                            Ok(AstBring {
                                                path: BringPath::File(format!("{}.iris", name)),
                                                items,
                                                span: bring_span,
                                                is_pub: false,
                                            })
                                        } else {
                                            // Legacy: bring module_name → treat as File("module_name.iris")
                                            Ok(AstBring {
                                                path: BringPath::File(format!("{}.iris", name)),
                                                items: None,
                                                span: bring_span,
                                                is_pub: false,
                                            })
                                        }
                                    }
                                }
                                Err(_) => Err(ParseError::UnexpectedToken {
                                    expected:
                                        "module path (\"file.iris\", std.name, or identifier)"
                                            .to_owned(),
                                    found: format!("{}", self.peek_tok()),
                                    span: self.current_span(),
                                }),
                            }
                        }
                    };
                    match bring {
                        Ok(b) => brings.push(b),
                        Err(e) => self.record_error(e),
                    }
                    pending_doc.take();
                }
                Token::Extern => match self.parse_extern_fn() {
                    Ok(mut f) => {
                        f.doc_comment = pending_doc.take();
                        extern_fns.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Pub => {
                    self.advance(); // consume 'pub'
                    match self.peek_tok().clone() {
                        Token::Extern => match self.parse_extern_fn() {
                            Ok(mut f) => {
                                f.doc_comment = pending_doc.take();
                                extern_fns.push(f);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::At if self.attrs_precede_extern() => match self.parse_extern_fn() {
                            Ok(mut f) => {
                                f.doc_comment = pending_doc.take();
                                extern_fns.push(f);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Def | Token::Async | Token::At => match self.parse_fn() {
                            Ok(mut func) => {
                                func.is_pub = true;
                                func.doc_comment = pending_doc.take();
                                functions.push(func);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Record => match self.parse_struct_def() {
                            Ok(mut s) => {
                                s.is_pub = true;
                                s.doc_comment = pending_doc.take();
                                structs.push(s);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Ident(_) if self.starts_copy_record() => {
                            match self.parse_struct_def() {
                                Ok(mut s) => {
                                    s.is_pub = true;
                                    s.doc_comment = pending_doc.take();
                                    structs.push(s);
                                }
                                Err(e) => {
                                    pending_doc.take();
                                    self.record_error(e);
                                }
                            }
                        }
                        Token::Choice => match self.parse_enum_def() {
                            Ok(mut e2) => {
                                e2.is_pub = true;
                                e2.doc_comment = pending_doc.take();
                                enums.push(e2);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Const => {
                            if matches!(self.peek_next_tok(), Token::Def) {
                                match self.parse_fn() {
                                    Ok(mut f) => {
                                        f.is_pub = true;
                                        f.is_const = true;
                                        f.doc_comment = pending_doc.take();
                                        functions.push(f);
                                    }
                                    Err(e) => {
                                        pending_doc.take();
                                        self.record_error(e);
                                    }
                                }
                            } else {
                                match self.parse_const_decl() {
                                    Ok(mut c) => {
                                        c.is_pub = true;
                                        c.doc_comment = pending_doc.take();
                                        consts.push(c);
                                    }
                                    Err(e) => {
                                        pending_doc.take();
                                        self.record_error(e);
                                    }
                                }
                            }
                        }
                        Token::Type => match self.parse_type_alias() {
                            Ok(mut t) => {
                                t.is_pub = true;
                                t.doc_comment = pending_doc.take();
                                type_aliases.push(t);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Trait => match self.parse_trait_def() {
                            Ok(mut t) => {
                                t.doc_comment = pending_doc.take();
                                traits.push(t);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Mod => match self.parse_module_def(true) {
                            Ok(m) => modules.push(m),
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        },
                        Token::Bring => {
                            let bring_span = self.current_span();
                            self.advance(); // consume 'bring'
                            let bring = match self.peek_tok().clone() {
                                Token::StringLit(path) => {
                                    self.advance();
                                    let items = self.parse_selective_items();
                                    Ok(AstBring {
                                        path: BringPath::File(path),
                                        items,
                                        span: bring_span,
                                        is_pub: true,
                                    })
                                }
                                _ => match self.expect_ident_or_keyword() {
                                    Ok(ident) => {
                                        let name = ident.name;
                                        if name == "std" && matches!(self.peek_tok(), Token::Dot) {
                                            self.advance();
                                            match self.expect_ident_or_keyword() {
                                                Ok(lib) => {
                                                    let items = self.parse_selective_items();
                                                    Ok(AstBring {
                                                        path: BringPath::Stdlib(lib.name),
                                                        items,
                                                        span: bring_span.merge(lib.span),
                                                        is_pub: true,
                                                    })
                                                }
                                                Err(e) => Err(e),
                                            }
                                        } else {
                                            let items = self.parse_selective_items();
                                            if items.is_some() {
                                                Ok(AstBring {
                                                    path: BringPath::File(format!("{}.iris", name)),
                                                    items,
                                                    span: bring_span,
                                                    is_pub: true,
                                                })
                                            } else {
                                                Ok(AstBring {
                                                    path: BringPath::File(format!("{}.iris", name)),
                                                    items: None,
                                                    span: bring_span,
                                                    is_pub: true,
                                                })
                                            }
                                        }
                                    }
                                    Err(_) => Err(ParseError::UnexpectedToken {
                                        expected: "module path after 'pub bring'".to_owned(),
                                        found: format!("{}", self.peek_tok()),
                                        span: self.current_span(),
                                    }),
                                },
                            };
                            match bring {
                                Ok(b) => brings.push(b),
                                Err(e) => self.record_error(e),
                            }
                            pending_doc.take();
                        }
                        _ => {
                            pending_doc.take();
                            self.record_error(ParseError::UnexpectedToken {
                                expected: "'def', 'record', 'choice', 'const', 'type', 'trait', or 'mod' after 'pub'".to_owned(),
                                found: format!("{}", self.peek_tok()),
                                span: self.current_span(),
                            });
                        }
                    }
                }
                Token::Mod => match self.parse_module_def(false) {
                    Ok(m) => modules.push(m),
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                _ => {
                    pending_doc.take();
                    self.record_error(ParseError::UnexpectedToken {
                        expected: "'choice', 'record', 'def', 'extern', 'model', 'const', 'type', 'trait', 'impl', 'effect', 'bring', or 'mod'".to_owned(),
                        found: format!("{}", self.peek_tok()),
                        span: self.current_span(),
                    });
                }
            }
            // Context-specific recovery can stop on a token that is valid at
            // another grammar level (for example a stray `}` at the root).
            // Always make progress so malformed input cannot hang the LSP or
            // compiler.
            if self.pos == iteration_start {
                self.advance();
            }
        }
        AstModule {
            source_lines: None,
            is_trial: false,
            carries_state: false,
            private_items: std::collections::HashSet::new(),
            name_uses: crate::compiler::which_file::NameUses::default(),
            module_brings: std::collections::HashMap::new(),
            enums,
            structs,
            functions,
            models,
            consts,
            type_aliases,
            traits,
            impls,
            effects,
            brings,
            extern_fns,
            modules,
            macros,
            state_vars,
        }
    }

    /// `var NAME: Type = value` at the top level: program state. The type is
    /// required, because the state outlives any one function's inference.
    fn parse_state_var(&mut self) -> Result<AstStateVar, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Var)?;
        let name = self.expect_ident()?;
        if !matches!(self.peek_tok(), Token::Colon) {
            return Err(ParseError::UnexpectedToken {
                expected: "':' and a type (program state needs one: `var count: i64 = 0`)"
                    .to_owned(),
                found: format!("{}", self.peek_tok()),
                span: self.current_span(),
            });
        }
        self.advance();
        let ty = self.parse_type()?;
        self.expect(&Token::Eq)?;
        let init = self.parse_expr()?;
        let end = init.span();
        Ok(AstStateVar {
            name,
            ty,
            init,
            span: start.merge(end),
            doc_comment: None,
        })
    }

    fn parse_module_def(&mut self, is_pub: bool) -> Result<AstModuleDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Mod)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut enums = Vec::new();
        let mut structs = Vec::new();
        let mut functions = Vec::new();
        let mut models = Vec::new();
        let mut consts = Vec::new();
        let mut type_aliases = Vec::new();
        let mut traits = Vec::new();
        let mut impls = Vec::new();
        let mut effects = Vec::new();
        let mut extern_fns = Vec::new();
        let mut sub_modules = Vec::new();
        let mut macros = Vec::new();
        let mut pending_doc: Option<String> = None;
        while !self.at_eof() && !self.peek_tok().eq(&Token::RBrace) {
            let iteration_start = self.pos;
            if let Token::DocComment(text) = self.peek_tok().clone() {
                self.advance();
                match &mut pending_doc {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&text);
                    }
                    None => {
                        pending_doc = Some(text);
                    }
                }
                continue;
            }
            match self.peek_tok().clone() {
                Token::Choice => match self.parse_enum_def() {
                    Ok(mut e) => {
                        e.is_pub = is_pub;
                        e.doc_comment = pending_doc.take();
                        enums.push(e);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Record => match self.parse_struct_def() {
                    Ok(mut s) => {
                        s.is_pub = is_pub;
                        s.doc_comment = pending_doc.take();
                        structs.push(s);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Ident(_) if self.starts_copy_record() => match self.parse_struct_def() {
                    Ok(mut s) => {
                        s.is_pub = is_pub;
                        s.doc_comment = pending_doc.take();
                        structs.push(s);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::At if self.attrs_precede_extern() => match self.parse_extern_fn() {
                    Ok(mut f) => {
                        f.doc_comment = pending_doc.take();
                        extern_fns.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Ident(_) if self.starts_static_assert() => {
                    pending_doc.take();
                    match self.parse_static_assert() {
                        Ok(f) => functions.push(f),
                        Err(e) => self.record_error(e),
                    }
                }
                Token::Def | Token::Async | Token::At => match self.parse_fn() {
                    Ok(mut f) => {
                        f.is_pub = is_pub;
                        f.doc_comment = pending_doc.take();
                        functions.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Model => match self.parse_model() {
                    Ok(mut m) => {
                        m.doc_comment = pending_doc.take();
                        models.push(m);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Const => {
                    if matches!(self.peek_next_tok(), Token::Def) {
                        match self.parse_fn() {
                            Ok(mut f) => {
                                f.is_pub = is_pub;
                                f.is_const = true;
                                f.doc_comment = pending_doc.take();
                                functions.push(f);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        }
                    } else {
                        match self.parse_const_decl() {
                            Ok(mut c) => {
                                c.is_pub = is_pub;
                                c.doc_comment = pending_doc.take();
                                consts.push(c);
                            }
                            Err(e) => {
                                pending_doc.take();
                                self.record_error(e);
                            }
                        }
                    }
                }
                Token::Type => match self.parse_type_alias() {
                    Ok(mut t) => {
                        t.is_pub = is_pub;
                        t.doc_comment = pending_doc.take();
                        type_aliases.push(t);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Trait => match self.parse_trait_def() {
                    Ok(mut t) => {
                        t.doc_comment = pending_doc.take();
                        traits.push(t);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Impl => match self.parse_impl_def() {
                    Ok(mut i) => {
                        i.doc_comment = pending_doc.take();
                        impls.push(i);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::DefMacro => match self.parse_macro_def() {
                    Ok(mut m) => {
                        m.doc_comment = pending_doc.take();
                        macros.push(m);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Effect => match self.parse_effect_def() {
                    Ok(mut eff) => {
                        eff.doc_comment = pending_doc.take();
                        effects.push(eff);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Extern => match self.parse_extern_fn() {
                    Ok(mut f) => {
                        f.doc_comment = pending_doc.take();
                        extern_fns.push(f);
                    }
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Mod => match self.parse_module_def(is_pub) {
                    Ok(m) => sub_modules.push(m),
                    Err(e) => {
                        pending_doc.take();
                        self.record_error(e);
                    }
                },
                Token::Pub => {
                    self.advance(); // consume 'pub'
                    match self.peek_tok().clone() {
                        Token::Def | Token::Async => match self.parse_fn() {
                            Ok(mut func) => {
                                func.is_pub = true;
                                functions.push(func);
                            }
                            Err(e) => self.record_error(e),
                        },
                        Token::Record => match self.parse_struct_def() {
                            Ok(mut s) => {
                                s.is_pub = true;
                                structs.push(s);
                            }
                            Err(e) => self.record_error(e),
                        },
                        Token::Ident(_) if self.starts_copy_record() => {
                            match self.parse_struct_def() {
                                Ok(mut s) => {
                                    s.is_pub = true;
                                    structs.push(s);
                                }
                                Err(e) => self.record_error(e),
                            }
                        }
                        Token::Choice => match self.parse_enum_def() {
                            Ok(mut e2) => {
                                e2.is_pub = true;
                                enums.push(e2);
                            }
                            Err(e) => self.record_error(e),
                        },
                        Token::Const => {
                            if matches!(self.peek_next_tok(), Token::Def) {
                                match self.parse_fn() {
                                    Ok(mut func) => {
                                        func.is_pub = true;
                                        func.is_const = true;
                                        functions.push(func);
                                    }
                                    Err(e) => self.record_error(e),
                                }
                            } else {
                                match self.parse_const_decl() {
                                    Ok(mut c) => {
                                        c.is_pub = true;
                                        consts.push(c);
                                    }
                                    Err(e) => self.record_error(e),
                                }
                            }
                        }
                        Token::Type => match self.parse_type_alias() {
                            Ok(mut t) => {
                                t.is_pub = true;
                                type_aliases.push(t);
                            }
                            Err(e) => self.record_error(e),
                        },
                        Token::Trait => match self.parse_trait_def() {
                            Ok(t) => traits.push(t),
                            Err(e) => self.record_error(e),
                        },
                        Token::Mod => match self.parse_module_def(true) {
                            Ok(m) => sub_modules.push(m),
                            Err(e) => self.record_error(e),
                        },
                        _ => {
                            self.record_error(ParseError::UnexpectedToken {
                                expected: "'def', 'record', 'choice', 'const', 'type', 'trait', or 'mod' after 'pub'".to_owned(),
                                found: format!("{}", self.peek_tok()),
                                span: self.current_span(),
                            });
                        }
                    }
                }
                _ => {
                    self.record_error(ParseError::UnexpectedToken {
                        expected: "'choice', 'record', 'def', 'const', 'type', 'trait', 'impl', 'effect', 'extern', or 'mod'".to_owned(),
                        found: format!("{}", self.peek_tok()),
                        span: self.current_span(),
                    });
                }
            }
            // `synchronize` deliberately preserves declaration starters and
            // closing braces. If one is invalid in an inline module, consume
            // it here rather than retrying the same token forever.
            if self.pos == iteration_start {
                self.advance();
            }
        }
        self.expect(&Token::RBrace)?;
        let end = self.current_span();
        Ok(AstModuleDef {
            name,
            enums,
            structs,
            functions,
            models,
            consts,
            type_aliases,
            traits,
            impls,
            effects,
            extern_fns,
            modules: sub_modules,
            macros,
            span: start.merge(end),
        })
    }

    fn parse_effect_def(&mut self) -> Result<AstEffectDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Effect)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut operations = Vec::new();
        while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
            let op_start = self.current_span();
            self.expect(&Token::Def)?;
            let op_name = self.expect_ident()?;
            self.expect(&Token::LParen)?;
            let params = self.parse_params()?;
            self.expect(&Token::RParen)?;
            self.expect(&Token::Arrow)?;
            let ret_ty = self.parse_type()?;
            if matches!(self.peek_tok(), Token::Semi) {
                self.advance();
            }
            let op_span = op_start.merge(self.current_span());
            operations.push(AstEffectOperation {
                name: op_name,
                params,
                ret_ty,
                span: op_span,
            });
        }
        let rbrace_span = self.expect(&Token::RBrace)?;
        let span = start.merge(rbrace_span);
        Ok(AstEffectDef {
            name,
            operations,
            span,
            doc_comment: None,
        })
    }

    /// Parses `extern ["C"] def name(params) -> ret_ty` (no body).
    /// Optionally preceded by `@link(name = "lib")` attributes.
    fn parse_extern_fn(&mut self) -> Result<crate::parser::ast::AstExternFn, ParseError> {
        use crate::parser::ast::AstExternFn;

        // Check for @link(name = "lib") or @link(lib = "lib") attribute before `extern`
        let mut link_lib: Option<String> = None;
        while matches!(self.peek_tok(), &Token::At) {
            let attr_span = self.advance().span;
            let attr_name = self.expect_ident()?;
            if (attr_name.name == "link" || attr_name.name == "link_name")
                && matches!(self.peek_tok(), &Token::LParen)
            {
                self.advance();
                // Eat optional `name = ` or `lib = ` prefix
                if let Token::Ident(ref s) = self.peek_tok().clone() {
                    if s == "name" || s == "lib" {
                        self.advance();
                        if matches!(self.peek_tok(), &Token::Eq) {
                            self.advance();
                        }
                    }
                }
                if let Token::StringLit(s) = self.advance().node.clone() {
                    link_lib = Some(s);
                }
                if matches!(self.peek_tok(), &Token::RParen) {
                    self.advance();
                }
            }
            let _ = attr_span;
        }

        let span_start = self.current_span();
        self.expect(&Token::Extern)?;

        // Optional calling convention: extern "C" def ...
        let abi = if matches!(self.peek_tok(), &Token::StringLit(_)) {
            match self.advance().node.clone() {
                Token::StringLit(s) => Some(s),
                _ => None,
            }
        } else {
            None
        };

        self.expect(&Token::Def)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), &Token::RParen) {
            let param_name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let ty = self.parse_type()?;
            params.push(crate::parser::ast::AstParam {
                name: param_name,
                ty,
                default: None,
            });
            if matches!(self.peek_tok(), &Token::Comma) {
                self.advance();
            }
        }
        self.expect(&Token::RParen)?;
        let ret_ty = if matches!(self.peek_tok(), &Token::Arrow) {
            self.advance();
            self.parse_type()?
        } else {
            AstType::Tuple(Vec::new(), self.current_span())
        };
        let effects = if matches!(self.peek_tok(), Token::Effect | Token::With) {
            self.advance();
            let mut effects = vec![self.expect_ident()?.name];
            while matches!(self.peek_tok(), Token::Comma) {
                self.advance();
                effects.push(self.expect_ident()?.name);
            }
            if effects.len() == 1 && effects[0] == "pure" {
                Some(Vec::new())
            } else {
                Some(effects)
            }
        } else {
            None
        };
        let span = span_start.merge(self.current_span());
        Ok(AstExternFn {
            name,
            params,
            ret_ty,
            abi,
            link_lib,
            effects,
            span,
            doc_comment: None,
        })
    }

    /// Parse a macro definition: `defmacro name(params) => body_expr`
    fn parse_macro_def(&mut self) -> Result<AstMacroDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::DefMacro)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
            let param = self.expect_ident()?;
            params.push(param.name);
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        self.expect(&Token::FatArrow)?;
        let body = self.parse_expr()?;
        let end = body.span();
        Ok(AstMacroDef {
            name,
            params,
            body: Box::new(body),
            span: start.merge(end),
            doc_comment: None,
        })
    }

    /// Parses a type name as a plain string (handles keywords like `i64`, `f64`, `bool`, `str`
    /// in addition to bare identifiers). Used for `impl Trait for TypeName`.
    fn parse_type_name_str(&mut self) -> Result<String, ParseError> {
        let name = match self.peek_tok().clone() {
            Token::I64 => {
                self.advance();
                "i64".to_owned()
            }
            Token::I32 => {
                self.advance();
                "i32".to_owned()
            }
            Token::F64 => {
                self.advance();
                "f64".to_owned()
            }
            Token::F32 => {
                self.advance();
                "f32".to_owned()
            }
            Token::Bool => {
                self.advance();
                "bool".to_owned()
            }
            Token::Str => {
                self.advance();
                "str".to_owned()
            }
            Token::Ident(n) => {
                let n = n.clone();
                self.advance();
                n
            }
            _ => {
                return Err(ParseError::UnexpectedToken {
                    expected: "type name".to_owned(),
                    found: format!("{}", self.peek_tok()),
                    span: self.current_span(),
                })
            }
        };
        let mut full_name = name;
        while matches!(self.peek_tok(), Token::Dot) {
            if let Token::Ident(ref subname) = self.peek_next_tok() {
                let subname = subname.clone();
                self.advance(); // consume '.'
                self.advance(); // consume subname
                full_name = format!("{}__{}", full_name, subname);
            } else {
                break;
            }
        }
        Ok(full_name)
    }

    /// Parses `trait Name { (type Name;)? (def method(params) -> type)* }`.
    fn parse_trait_def(&mut self) -> Result<AstTraitDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Trait)?;
        let name = self.expect_ident()?;
        // `trait Container[T]` / `trait Mappable[F[_]]`. Reuses the same
        // parameter parser as functions and impls, so `F[_]` is accepted
        // wherever `T` is.
        let type_params = if matches!(self.peek_tok(), Token::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };
        self.expect(&Token::LBrace)?;
        let mut assoc_types = Vec::new();
        let mut methods = Vec::new();
        while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
            // Doc comments on trait methods are allowed and not kept.
            if matches!(self.peek_tok(), Token::DocComment(_)) {
                self.advance();
                continue;
            }
            if matches!(self.peek_tok(), Token::Type) {
                self.advance(); // consume 'type'
                let aname = self.expect_ident()?;
                assoc_types.push(AstAssocTypeDecl {
                    name: aname.clone(),
                    span: aname.span,
                });
                continue;
            }
            let m_start = self.current_span();
            self.expect(&Token::Def)?;
            let m_name = self.expect_ident()?;
            self.expect(&Token::LParen)?;
            let mut params = Vec::new();
            while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                let pname = self.expect_ident()?;
                // Allow bare `self` without type annotation.
                let pty = if pname.name == "self"
                    && matches!(self.peek_tok(), Token::Comma | Token::RParen)
                {
                    AstType::Named("self".to_string(), self.current_span())
                } else {
                    self.expect(&Token::Colon)?;
                    self.parse_type()?
                };
                params.push(AstParam {
                    name: pname,
                    ty: pty,
                    default: None,
                });
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                }
            }
            self.expect(&Token::RParen)?;
            self.expect(&Token::Arrow)?;
            let ret = self.parse_type()?;
            // Effect bound on the declaration, mirroring `parse_function`. A
            // trait method could not carry one at all before this: the clause
            // was a parse error, so a trait had no way to state the effects its
            // implementations are permitted to perform. See known-issues #10.
            let m_effects = if self.peek_tok() == &Token::Effect || self.peek_tok() == &Token::With
            {
                self.advance();
                let mut effs = Vec::new();
                effs.push(self.expect_ident()?.name);
                while self.peek_tok() == &Token::Comma {
                    self.advance();
                    effs.push(self.expect_ident()?.name);
                }
                effs
            } else {
                Vec::new()
            };
            let (body, m_end) = if matches!(self.peek_tok(), Token::LBrace) {
                let block = self.parse_block()?;
                let end = block.span;
                (Some(block), end)
            } else {
                (None, ret.span())
            };
            methods.push(AstTraitMethod {
                name: m_name,
                params,
                return_ty: ret,
                effects: m_effects,
                body,
                span: m_start.merge(m_end),
            });
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstTraitDef {
            name,
            type_params,
            assoc_types,
            methods,
            span: start.merge(end),
            doc_comment: None,
        })
    }

    /// Parses either:
    /// - `impl TraitName for TypeName { ... }` — trait implementation
    /// - `impl TypeName { ... }` — standalone struct methods (trait_name = "")
    /// - `impl[T where T: Trait] TraitName for T { ... }` — blanket impl
    fn parse_impl_def(&mut self) -> Result<AstImplDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Impl)?;

        // Parse optional generic parameters: `impl[T where T: Trait]`
        let generic_params = if matches!(self.peek_tok(), Token::LBracket) {
            self.parse_generic_params()?
        } else {
            Vec::new()
        };

        // Disambiguate: if the token after the first ident is `for`, it's a trait impl.
        // Otherwise it's a standalone struct impl block.
        let first_name = self.parse_type_name_str()?;
        // `impl Container[i64] for IntBox` -- arguments for the trait's own
        // generic parameters. Distinct from `impl[T] Trait for X`, which is a
        // blanket impl and puts its brackets before the trait name.
        let trait_args = if matches!(self.peek_tok(), Token::LBracket) {
            self.advance();
            let mut args = Vec::new();
            while !matches!(self.peek_tok(), Token::RBracket | Token::Eof) {
                // A bare constructor name is a legitimate argument for a
                // higher-kinded parameter -- `impl Mappable[list] for X` binds
                // `F` to the *constructor* `list`, not to a complete type.
                // `parse_type` cannot accept it, because on its own `list`
                // demands an element: it would report "expected '<'".
                let bare_ctor = matches!(self.peek_at(1), Token::Comma | Token::RBracket);
                if bare_ctor {
                    let span = self.current_span();
                    let n = match self.peek_tok().clone() {
                        Token::Ident(name) => {
                            self.advance();
                            name
                        }
                        _ => self.parse_type_name_str()?,
                    };
                    args.push(AstType::Named(n, span));
                } else {
                    args.push(self.parse_type()?);
                }
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                }
            }
            self.expect(&Token::RBracket)?;
            args
        } else {
            Vec::new()
        };
        let mut target_ty: Option<AstType> = None;
        let (trait_name, type_name) = if matches!(self.peek_tok(), Token::For) {
            self.advance(); // consume `for`
            let tspan = self.current_span();
            let type_name = self.parse_type_name_str()?;
            // The target may be generic: `impl Show for list<i64>`. Only the
            // bare name was accepted before, so a container could never be the
            // target of an impl and no trait could span `list` and `option`.
            if matches!(self.peek_tok(), Token::LAngle) {
                self.advance();
                let mut targs = Vec::new();
                while !matches!(self.peek_tok(), Token::RAngle | Token::Eof) {
                    targs.push(self.parse_type()?);
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                    }
                }
                self.expect(&Token::RAngle)?;
                target_ty = Some(match type_name.as_str() {
                    "list" => AstType::List(Box::new(targs[0].clone()), tspan),
                    "option" => AstType::Option(Box::new(targs[0].clone()), tspan),
                    "map" if targs.len() >= 2 => AstType::Map(
                        Box::new(targs[0].clone()),
                        Box::new(targs[1].clone()),
                        tspan,
                    ),
                    _ => AstType::Generic {
                        name: type_name.clone(),
                        args: targs,
                        span: tspan,
                    },
                });
            }
            (first_name, type_name)
        } else {
            // Standalone `impl TypeName { ... }` — no trait
            ("".to_string(), first_name)
        };
        self.expect(&Token::LBrace)?;
        let mut assoc_type_bindings = Vec::new();
        let mut methods = Vec::new();
        let mut pending_doc: Option<String> = None;
        while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
            // `/// ...` before a method documents it, as at the top level.
            if let Token::DocComment(text) = self.peek_tok().clone() {
                self.advance();
                match &mut pending_doc {
                    Some(existing) => {
                        existing.push('\n');
                        existing.push_str(&text);
                    }
                    None => pending_doc = Some(text),
                }
                continue;
            }
            if matches!(self.peek_tok(), Token::Type) {
                pending_doc = None;
                self.advance(); // consume 'type'
                let aname = self.expect_ident()?.name;
                self.expect(&Token::Eq)?;
                let ty = self.parse_type()?;
                assoc_type_bindings.push((aname, ty));
                continue;
            }
            let mut method = self.parse_fn()?;
            if let Some(doc) = pending_doc.take() {
                method.doc_comment = Some(doc);
            }
            methods.push(method);
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstImplDef {
            trait_name,
            trait_args,
            type_name,
            target_ty,
            generic_params,
            assoc_type_bindings,
            methods,
            span: start.merge(end),
            doc_comment: None,
            file: String::new(),
        })
    }

    /// Parses `type Name = Type`.
    fn parse_type_alias(&mut self) -> Result<AstTypeAlias, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Type)?;
        let name = self.expect_ident()?.name;
        let params = match self.peek_tok() {
            Token::LBracket => self.parse_alias_params()?,
            _ => Vec::new(),
        };
        self.expect(&Token::Eq)?;
        let ty = self.parse_type()?;
        let end = start; // span is approximate — just use the keyword span
        Ok(AstTypeAlias {
            name,
            params,
            ty,
            span: start.merge(end),
            is_pub: false,
            doc_comment: None,
        })
    }

    /// `[A, B]` of `type Either[A, B] = result<A, B>`: plain names.
    fn parse_alias_params(&mut self) -> Result<Vec<String>, ParseError> {
        self.expect(&Token::LBracket)?;
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), Token::RBracket) {
            let param = self.expect_ident()?;
            if params.contains(&param.name) {
                return Err(ParseError::rich(
                    "E0106",
                    crate::diagnostics::Diagnostic::error(format!(
                        "`{}` is already a parameter of this alias",
                        param.name
                    ))
                    .with_primary_span(
                        param.span.start.0,
                        param.span.end.0,
                        None,
                    ),
                ));
            }
            params.push(param.name);
            if !matches!(self.peek_tok(), Token::Comma) {
                break;
            }
            self.advance();
        }
        self.expect(&Token::RBracket)?;
        Ok(params)
    }

    /// Parses `const NAME [: type] = expr`.
    fn parse_const_decl(&mut self) -> Result<AstConst, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Const)?;
        let name = self.expect_ident()?;
        let ty = if matches!(self.peek_tok(), Token::Colon) {
            self.advance();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&Token::Eq)?;
        let value = self.parse_expr()?;
        let end = value.span();
        Ok(AstConst {
            name,
            ty,
            value,
            span: start.merge(end),
            is_pub: false,
            doc_comment: None,
        })
    }

    fn skip_doc_comments(&mut self) {
        while matches!(self.peek_tok(), Token::DocComment(_)) {
            self.advance();
        }
    }

    fn parse_enum_def(&mut self) -> Result<AstEnumDef, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Choice)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut variants = Vec::new();
        loop {
            // `///` above a variant documents it; variants keep no doc text.
            self.skip_doc_comments();
            if matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                break;
            }
            let v_start = self.current_span();
            let v_name = self.expect_ident()?;
            // Optionally parse payload types: `Variant(T1, T2, ...)`.
            let fields = if matches!(self.peek_tok(), Token::LParen) {
                self.advance(); // consume '('
                let mut tys = Vec::new();
                while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                    tys.push(self.parse_type()?);
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                    }
                }
                self.expect(&Token::RParen)?;
                tys
            } else {
                Vec::new()
            };
            let v_end = self.current_span();
            variants.push(AstEnumVariant {
                name: v_name,
                fields,
                span: v_start.merge(v_end),
            });
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstEnumDef {
            name,
            variants,
            span: start.merge(end),
            is_pub: false,
            doc_comment: None,
        })
    }

    fn parse_struct_def(&mut self) -> Result<AstStructDef, ParseError> {
        let start = self.current_span();
        let is_copy = if self.starts_copy_record() {
            self.advance(); // consume contextual 'copy'
            true
        } else {
            false
        };
        self.expect(&Token::Record)?;
        let name = self.expect_ident()?;
        // Optional type parameters: `[T, U, ...]`
        let type_params = if matches!(self.peek_tok(), Token::LBracket) {
            self.advance(); // consume '['
            let mut ty_params = Vec::new();
            while !matches!(self.peek_tok(), Token::RBracket | Token::Eof) {
                let tp = self.parse_generic_param()?;
                ty_params.push(tp);
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RBracket)?;
            ty_params
        } else {
            Vec::new()
        };
        self.expect(&Token::LBrace)?;
        let mut fields = Vec::new();
        loop {
            // `///` above a field documents it; fields keep no doc text.
            self.skip_doc_comments();
            if matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                break;
            }
            let field_name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let ty = self.parse_type()?;
            let default = if matches!(self.peek_tok(), Token::Eq) {
                self.advance(); // consume '='
                Some(self.parse_expr()?)
            } else {
                None
            };
            fields.push(AstFieldDef {
                name: field_name,
                ty,
                default,
            });
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstStructDef {
            name,
            type_params,
            fields,
            span: start.merge(end),
            is_copy,
            is_pub: false,
            doc_comment: None,
        })
    }

    fn parse_generic_param(&mut self) -> Result<AstGenericParam, ParseError> {
        if matches!(self.peek_tok(), Token::Const) {
            self.advance(); // consume "const"
            let name = self.expect_ident()?.name;
            self.expect(&Token::Colon)?;
            let kind = self.parse_type()?;
            Ok(AstGenericParam::Const {
                name,
                kind: Box::new(kind),
            })
        } else {
            let variance = if matches!(self.peek_tok(), Token::Plus) {
                self.advance();
                Variance::Covariant
            } else if matches!(self.peek_tok(), Token::Minus) {
                self.advance();
                Variance::Contravariant
            } else {
                Variance::Invariant
            };
            let tp = self.expect_ident()?;

            // Check for HKT: `F[T, U]`
            let mut nested = Vec::new();
            if matches!(self.peek_tok(), Token::LBracket) {
                self.advance(); // consume '['
                while !matches!(self.peek_tok(), Token::RBracket | Token::Eof) {
                    let param = self.parse_generic_param()?;
                    nested.push(param);
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&Token::RBracket)?;
            }

            let mut bounds = Vec::new();
            // Parse optional "where T: Trait [, Trait2 ...]" constraint.
            if matches!(self.peek_tok(), Token::Ident(ref w) if w == "where") {
                self.advance(); // consume "where"
                                // Consume repeated type param name if present (e.g., "T" in "where T: Ord").
                if matches!(self.peek_tok(), Token::Ident(_)) {
                    self.advance();
                }
                self.expect(&Token::Colon)?;
                while matches!(self.peek_tok(), Token::Ident(_)) {
                    let trait_name = self.expect_ident()?.name;
                    bounds.push(trait_name);
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
            }

            if nested.is_empty() {
                Ok(AstGenericParam::Type(tp.name, bounds, variance))
            } else {
                Ok(AstGenericParam::Hkt(tp.name, nested, bounds, variance))
            }
        }
    }

    /// Parse a bracket-delimited list of generic params: `[T, U where U: Ord, const N: usize]`.
    fn parse_generic_params(&mut self) -> Result<Vec<AstGenericParam>, ParseError> {
        self.expect(&Token::LBracket)?;
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), Token::RBracket | Token::Eof) {
            params.push(self.parse_generic_param()?);
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&Token::RBracket)?;
        Ok(params)
    }

    fn parse_fn(&mut self) -> Result<AstFunction, ParseError> {
        let start = self.current_span();
        // Optional @attr annotations before async/def
        let mut attrs = Vec::new();
        while matches!(self.peek_tok(), Token::At) {
            let attr_span = self.current_span();
            self.advance(); // consume '@'
            let attr_name = self.expect_ident()?.name;
            // Optional arguments: @attr(arg1, arg2=value, ...)
            let mut args = Vec::new();
            if matches!(self.peek_tok(), Token::LParen) {
                self.advance(); // consume '('
                if !matches!(self.peek_tok(), Token::RParen) {
                    loop {
                        let arg_expr = self.parse_expr()?;
                        args.push(arg_expr);
                        if matches!(self.peek_tok(), Token::Comma) {
                            self.advance();
                            if matches!(self.peek_tok(), Token::RParen) {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                self.expect(&Token::RParen)?;
            }
            attrs.push(AstAttribute {
                name: attr_name,
                args,
                span: attr_span,
            });
        }
        // Optional const keyword before async/def
        let is_const = if matches!(self.peek_tok(), Token::Const) {
            self.advance();
            true
        } else {
            false
        };
        // Optional async keyword before def
        let is_async = if matches!(self.peek_tok(), Token::Async) {
            self.advance();
            true
        } else {
            false
        };
        self.expect(&Token::Def)?;
        let name = self.expect_ident()?;
        // Optional type parameters: `[T, U, ...]`
        // Supports optional "where T: Trait" constraint annotation (parsed and discarded).
        // Example: `def max[T where T: Ord](a: T, b: T) -> T`
        let type_params = if matches!(self.peek_tok(), Token::LBracket) {
            self.advance(); // consume '['
            let mut ty_params = Vec::new();
            while !matches!(self.peek_tok(), Token::RBracket | Token::Eof) {
                let tp = self.parse_generic_param()?;
                ty_params.push(tp);
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&Token::RBracket)?;
            ty_params
        } else {
            Vec::new()
        };
        self.expect(&Token::LParen)?;
        let params = self.parse_params()?;
        let close = self.expect(&Token::RParen)?;
        // No `-> T`: the function returns `unit`, as if `-> unit` were written.
        let return_ty = if matches!(self.peek_tok(), Token::Arrow) {
            self.advance();
            self.parse_type()?
        } else {
            AstType::Named("unit".to_owned(), close)
        };
        let effects = if self.peek_tok() == &Token::Effect || self.peek_tok() == &Token::With {
            self.advance();
            let mut effs = Vec::new();
            effs.push(self.expect_ident()?.name);
            while self.peek_tok() == &Token::Comma {
                self.advance();
                effs.push(self.expect_ident()?.name);
            }
            effs
        } else {
            Vec::new()
        };
        let body = self.parse_block()?;
        let span = start.merge(body.span);
        Ok(AstFunction {
            name,
            is_pub: false, // set to true by parse_module when preceded by `pub`
            type_params,
            params,
            return_ty,
            effects,
            body,
            span,
            is_async,
            is_const,
            attrs,
            doc_comment: None,
        })
    }

    // -----------------------------------------------------------------------
    // Model definitions
    // -----------------------------------------------------------------------

    fn parse_model(&mut self) -> Result<AstModel, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Model)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;

        let mut inputs = Vec::new();
        let mut layers = Vec::new();
        let mut outputs = Vec::new();

        loop {
            match self.peek_tok().clone() {
                Token::RBrace | Token::Eof => break,
                Token::Ident(ref kw) if kw == "input" => inputs.push(self.parse_model_input()?),
                Token::Ident(ref kw) if kw == "layer" => layers.push(self.parse_layer()?),
                Token::Ident(ref kw) if kw == "output" => outputs.push(self.parse_model_output()?),
                _ => {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'input', 'layer', or 'output'".to_owned(),
                        found: format!("{}", self.peek_tok()),
                        span: self.current_span(),
                    })
                }
            }
        }

        let end = self.expect(&Token::RBrace)?;
        Ok(AstModel {
            name,
            inputs,
            layers,
            outputs,
            span: start.merge(end),
            doc_comment: None,
        })
    }

    fn parse_model_input(&mut self) -> Result<AstModelInput, ParseError> {
        let start = self.current_span();
        self.advance(); // consume 'input' (already matched as Ident("input"))
        let name = self.expect_ident()?;
        self.expect(&Token::Colon)?;
        let ty = self.parse_type()?;
        let end = ty.span();
        Ok(AstModelInput {
            name,
            ty,
            span: start.merge(end),
        })
    }

    fn parse_layer(&mut self) -> Result<AstLayer, ParseError> {
        let start = self.current_span();
        self.advance(); // consume 'layer' (already matched as Ident("layer"))
        let name = self.expect_ident()?;
        let op = self.expect_ident()?;
        let (input_refs, params) = if matches!(self.peek_tok(), Token::LParen) {
            self.parse_layer_params()?
        } else {
            (vec![], vec![])
        };
        let end = self.tokens[self.pos - 1].span;
        Ok(AstLayer {
            name,
            op,
            input_refs,
            params,
            span: start.merge(end),
        })
    }

    /// Parses `( [arg, ...] )` where each arg is either:
    /// - `IDENT "=" primary`  → keyword hyperparameter
    /// - `IDENT`              → explicit input reference (bare ident, no `=`)
    fn parse_layer_params(&mut self) -> Result<(Vec<Ident>, Vec<AstLayerParam>), ParseError> {
        self.expect(&Token::LParen)?;
        let mut input_refs = Vec::new();
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), Token::RParen | Token::Eof) {
            if matches!(self.peek_tok(), Token::Ident(_))
                && matches!(self.peek_next_tok(), Token::Eq)
            {
                // keyword param: key = value
                let key = self.expect_ident()?;
                self.expect(&Token::Eq)?;
                let value = self.parse_primary()?;
                let end = value.span();
                params.push(AstLayerParam {
                    span: key.span.merge(end),
                    key,
                    value,
                });
            } else {
                // input ref: bare ident
                input_refs.push(self.expect_ident()?);
            }
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        self.expect(&Token::RParen)?;
        Ok((input_refs, params))
    }

    fn parse_model_output(&mut self) -> Result<AstModelOutput, ParseError> {
        let start = self.current_span();
        self.advance(); // consume 'output' (already matched as Ident("output"))
        let name = self.expect_ident()?;
        let end = name.span;
        Ok(AstModelOutput {
            name,
            span: start.merge(end),
        })
    }

    fn parse_params(&mut self) -> Result<Vec<AstParam>, ParseError> {
        let mut params = Vec::new();
        if matches!(self.peek_tok(), Token::RParen) {
            return Ok(params);
        }
        params.push(self.parse_param()?);
        while matches!(self.peek_tok(), Token::Comma) {
            self.advance(); // consume ','
            if matches!(self.peek_tok(), Token::RParen) {
                break; // trailing comma
            }
            params.push(self.parse_param()?);
        }
        Ok(params)
    }

    fn parse_param(&mut self) -> Result<AstParam, ParseError> {
        let name = self.expect_ident()?;
        // Allow bare `self` without type annotation (trait/impl methods).
        if name.name == "self" && matches!(self.peek_tok(), Token::Comma | Token::RParen) {
            return Ok(AstParam {
                name,
                ty: AstType::Named("self".to_string(), self.current_span()),
                default: None,
            });
        }
        self.expect(&Token::Colon)?;
        let ty = self.parse_type()?;
        let default = if matches!(self.peek_tok(), Token::Eq) {
            self.advance(); // consume '='
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(AstParam { name, ty, default })
    }

    // -----------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------

    fn parse_type(&mut self) -> Result<AstType, ParseError> {
        if self.depth >= MAX_PARSER_DEPTH {
            return Err(ParseError::RecursionLimitExceeded {
                context: "type".to_string(),
                span: self.current_span(),
            });
        }
        self.depth += 1;
        let start = self.current_span();
        let res = self.parse_type_inner();
        self.depth = self.depth.saturating_sub(1);
        let ty = res?;
        if matches!(self.peek_tok(), Token::LBracket)
            && !self.at_line_start()
            && matches!(self.peek_next_tok(), Token::RBracket)
        {
            let open = self.current_span();
            let close = self.tokens[self.pos + 1].span;
            if open.end == close.start {
                return Err(super::hints::brackets_list_type(
                    start.merge(ty.span()),
                    open.merge(close),
                ));
            }
        }
        Ok(ty)
    }

    fn parse_type_inner(&mut self) -> Result<AstType, ParseError> {
        let span = self.current_span();
        match self.peek_tok().clone() {
            Token::F32 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::F32, span))
            }
            Token::F64 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::F64, span))
            }
            Token::I32 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::I32, span))
            }
            Token::I64 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::I64, span))
            }
            Token::Bool => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::Bool, span))
            }
            Token::I8 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::I8, span))
            }
            Token::U8 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::U8, span))
            }
            Token::U32 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::U32, span))
            }
            Token::U64 => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::U64, span))
            }
            Token::Usize => {
                self.advance();
                Ok(AstType::Scalar(AstScalarKind::USize, span))
            }
            Token::Tensor => self.parse_tensor_type(span),
            Token::Str => {
                self.advance();
                Ok(AstType::Named("str".to_string(), span))
            }
            Token::LBracket => self.parse_bracket_type(span),
            Token::Dyn => self.parse_dyn_type(span),
            Token::Ident(name) => self.parse_ident_type(name, span),
            Token::LParen => self.parse_paren_or_fn_type(span),
            Token::Pipe => self.parse_pipe_closure_type(span, false),
            Token::PipePipe => self.parse_pipe_closure_type(span, true),
            Token::Amp => self.parse_ref_type(span),
            Token::IntLit(n) => {
                self.advance();
                Ok(AstType::ConstInt(n, span))
            }
            _ => Err(ParseError::UnexpectedToken {
                expected: "type".to_owned(),
                found: format!("{}", self.peek_tok()),
                span,
            }),
        }
    }

    #[inline(never)]
    fn parse_tensor_type(&mut self, span: Span) -> Result<AstType, ParseError> {
        self.advance();
        self.expect(&Token::LAngle)?;
        let dtype = self.parse_scalar_kind()?;
        self.expect(&Token::Comma)?;
        self.expect(&Token::LBracket)?;
        let dims = self.parse_dims()?;
        self.expect(&Token::RBracket)?;
        let end = self.expect(&Token::RAngle)?;
        Ok(AstType::Tensor {
            dtype,
            dims,
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_bracket_type(&mut self, span: Span) -> Result<AstType, ParseError> {
        // [T; N] — fixed-length array type or [T] — unsized slice type
        self.advance(); // consume '['
        let elem = self.parse_type()?;
        if self.peek_tok() == &Token::Semi {
            self.advance(); // consume ';'
            let expr = self.parse_expr()?;
            let (len, len_expr) = match &expr {
                AstExpr::IntLit { value, .. } if *value >= 0 => (*value as usize, None),
                AstExpr::Ident(_) => (0, Some(Box::new(expr))),
                _ => {
                    let eval_res =
                        crate::pass::const_eval::ConstEvaluator::new().eval_array_len(&expr);
                    match eval_res {
                        Ok(n) => (n, Some(Box::new(expr))),
                        Err(_) => (0, Some(Box::new(expr))),
                    }
                }
            };
            let end = self.expect(&Token::RBracket)?;
            Ok(AstType::Array {
                elem: Box::new(elem),
                len,
                len_expr,
                span: span.merge(end),
            })
        } else {
            let end = self.expect(&Token::RBracket)?;
            Ok(AstType::Slice(Box::new(elem), span.merge(end)))
        }
    }

    #[inline(never)]
    fn parse_dyn_type(&mut self, span: Span) -> Result<AstType, ParseError> {
        self.advance();
        let first = self.expect_ident()?;
        let (trait_name, end) = if matches!(self.peek_tok(), Token::Dot) {
            self.advance();
            let item = self.expect_ident()?;
            (format!("{}.{}", first.name, item.name), item.span)
        } else {
            (first.name, first.span)
        };
        Ok(AstType::DynTrait {
            trait_name,
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_single_type_arg(&mut self) -> Result<(AstType, Span), ParseError> {
        self.advance();
        self.expect(&Token::LAngle)?;
        let inner = self.parse_type()?;
        let end = self.expect(&Token::RAngle)?;
        Ok((inner, end))
    }

    #[inline(never)]
    fn parse_two_type_args(&mut self) -> Result<(AstType, AstType, Span), ParseError> {
        self.advance();
        self.expect(&Token::LAngle)?;
        let first = self.parse_type()?;
        self.expect(&Token::Comma)?;
        let second = self.parse_type()?;
        let end = self.expect(&Token::RAngle)?;
        Ok((first, second, end))
    }

    #[inline(never)]
    fn parse_ident_type(&mut self, name: String, span: Span) -> Result<AstType, ParseError> {
        match name.as_str() {
            "chan" | "atomic" | "mutex" | "grad" | "sparse" | "weak_ref" | "list" | "option" => {
                let (inner, end) = self.parse_single_type_arg()?;
                let merged = span.merge(end);
                let boxed = Box::new(inner);
                return Ok(match name.as_str() {
                    "chan" => AstType::Chan(boxed, merged),
                    "atomic" => AstType::Atomic(boxed, merged),
                    "mutex" => AstType::Mutex(boxed, merged),
                    "grad" => AstType::Grad(boxed, merged),
                    "sparse" => AstType::Sparse(boxed, merged),
                    "weak_ref" => AstType::WeakRef(boxed, merged),
                    "list" => AstType::List(boxed, merged),
                    _ => AstType::Option(boxed, merged),
                });
            }
            "map" => {
                let (k, v, end) = self.parse_two_type_args()?;
                return Ok(AstType::Map(Box::new(k), Box::new(v), span.merge(end)));
            }
            "result" => {
                let (ok_ty, err_ty, end) = self.parse_two_type_args()?;
                return Ok(AstType::Result(
                    Box::new(ok_ty),
                    Box::new(err_ty),
                    span.merge(end),
                ));
            }
            _ => {}
        }

        self.advance();
        // Check for generic type args: `Name<T, U, ...>`
        if matches!(self.peek_tok(), Token::LAngle) {
            self.advance(); // consume '<'
            let mut args = Vec::new();
            while !matches!(self.peek_tok(), Token::RAngle | Token::Eof) {
                let arg = self.parse_type()?;
                args.push(arg);
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            let end = self.expect(&Token::RAngle)?;
            return Ok(AstType::Generic {
                name,
                args,
                span: span.merge(end),
            });
        }
        // Check for associated type: `Self::Item` or `T::Item`
        if matches!(self.peek_tok(), Token::DoubleColon) {
            self.advance(); // consume '::'
            let assoc_ident = self.expect_ident()?;
            return Ok(AstType::AssocType {
                base: name,
                assoc_name: assoc_ident.name,
                span: span.merge(assoc_ident.span),
            });
        }
        let mut full_name = name;
        let mut current_span = span;
        while matches!(self.peek_tok(), Token::Dot) {
            if let Token::Ident(ref subname) = self.peek_next_tok() {
                let subname = subname.clone();
                self.advance(); // consume '.'
                let next_span = self.advance().span; // consume subname
                full_name = format!("{}__{}", full_name, subname);
                current_span = current_span.merge(next_span);
            } else {
                break;
            }
        }
        Ok(AstType::Named(full_name, current_span))
    }

    #[inline(never)]
    fn parse_paren_or_fn_type(&mut self, span: Span) -> Result<AstType, ParseError> {
        self.advance(); // consume '('
        let mut elems = Vec::new();
        if !matches!(self.peek_tok(), Token::RParen) {
            elems.push(self.parse_type()?);
            while matches!(self.peek_tok(), Token::Comma) {
                self.advance();
                if matches!(self.peek_tok(), Token::RParen) {
                    break;
                }
                elems.push(self.parse_type()?);
            }
        }
        let end = self.expect(&Token::RParen)?;
        // Check for function type: (T1, T2) -> R
        if matches!(self.peek_tok(), Token::Arrow) {
            self.advance(); // consume '->'
            let ret = self.parse_type()?;
            let ret_span = ret.span();
            let effects = self.parse_function_type_effects()?;
            Ok(AstType::Fn {
                params: elems,
                ret: Box::new(ret),
                effects,
                span: span.merge(ret_span),
            })
        } else if elems.is_empty() {
            // Another way to write `unit`: one type, not two that do not fit.
            Ok(AstType::Named("unit".to_owned(), span.merge(end)))
        } else {
            Ok(AstType::Tuple(elems, span.merge(end)))
        }
    }

    #[inline(never)]
    fn parse_pipe_closure_type(
        &mut self,
        span: Span,
        zero_params: bool,
    ) -> Result<AstType, ParseError> {
        let params = if zero_params {
            self.advance(); // consume '||'
            Vec::new()
        } else {
            self.advance(); // consume '|'
            let mut params = Vec::new();
            while !matches!(self.peek_tok(), Token::Pipe | Token::Eof) {
                params.push(self.parse_type()?);
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                }
            }
            let _end = self.expect(&Token::Pipe)?;
            params
        };
        self.expect(&Token::Arrow)?;
        let ret = self.parse_type()?;
        let ret_span = ret.span();
        let effects = self.parse_function_type_effects()?;
        Ok(AstType::Fn {
            params,
            ret: Box::new(ret),
            effects,
            span: span.merge(ret_span),
        })
    }

    #[inline(never)]
    fn parse_ref_type(&mut self, span: Span) -> Result<AstType, ParseError> {
        self.advance(); // consume '&'
        if matches!(self.peek_tok(), Token::Ident(ref kw) if kw == "mut") {
            self.advance(); // consume 'mut'
            let inner = self.parse_type()?;
            let end = inner.span();
            Ok(AstType::RefMut(Box::new(inner), span.merge(end)))
        } else {
            let inner = self.parse_type()?;
            let end = inner.span();
            Ok(AstType::Ref(Box::new(inner), span.merge(end)))
        }
    }

    /// Parse the row attached to a function *type*, such as
    /// `|i64| -> i64 effect io, alloc` or `|T| -> T effect E`.
    ///
    /// This deliberately accepts only `effect`, not the declaration-level
    /// legacy spelling `with`: in a type, `with` already denotes an effect-mask
    /// type and accepting it here would make nested return types ambiguous.
    fn parse_function_type_effects(&mut self) -> Result<Vec<String>, ParseError> {
        if !matches!(self.peek_tok(), Token::Effect) {
            return Ok(Vec::new());
        }
        self.advance();
        let mut effects = vec![self.expect_ident()?.name];
        while matches!(self.peek_tok(), Token::Comma) {
            self.advance();
            effects.push(self.expect_ident()?.name);
        }
        Ok(effects)
    }

    fn parse_scalar_kind(&mut self) -> Result<AstScalarKind, ParseError> {
        let span = self.current_span();
        match self.peek_tok().clone() {
            Token::F32 => {
                self.advance();
                Ok(AstScalarKind::F32)
            }
            Token::F64 => {
                self.advance();
                Ok(AstScalarKind::F64)
            }
            Token::I32 => {
                self.advance();
                Ok(AstScalarKind::I32)
            }
            Token::I64 => {
                self.advance();
                Ok(AstScalarKind::I64)
            }
            Token::Bool => {
                self.advance();
                Ok(AstScalarKind::Bool)
            }
            _ => Err(ParseError::UnexpectedToken {
                expected: "scalar type (f32, f64, i32, i64, bool)".to_owned(),
                found: format!("{}", self.peek_tok()),
                span,
            }),
        }
    }

    fn parse_dims(&mut self) -> Result<Vec<AstDim>, ParseError> {
        let mut dims = Vec::new();
        if matches!(self.peek_tok(), Token::RBracket) {
            return Ok(dims);
        }
        dims.push(self.parse_dim()?);
        while matches!(self.peek_tok(), Token::Comma) {
            self.advance();
            if matches!(self.peek_tok(), Token::RBracket) {
                break;
            }
            dims.push(self.parse_dim()?);
        }
        Ok(dims)
    }

    fn parse_dim(&mut self) -> Result<AstDim, ParseError> {
        let span = self.current_span();
        match self.peek_tok().clone() {
            Token::IntLit(n) => {
                self.advance();
                Ok(AstDim::Literal(n as u64))
            }
            Token::Ident(name) => {
                self.advance();
                Ok(AstDim::Symbol(Ident { name, span }))
            }
            _ => Err(ParseError::UnexpectedToken {
                expected: "integer literal or identifier for dimension".to_owned(),
                found: format!("{}", self.peek_tok()),
                span,
            }),
        }
    }

    // -----------------------------------------------------------------------
    // Blocks and statements
    // -----------------------------------------------------------------------

    /// The body of a loop. It gives no value, whatever its last expression
    /// is: `for i in 0..3 { if i > 0 { f(i) } else { g(i) } }`, where `f` and
    /// `g` return different types.
    fn parse_loop_body(&mut self) -> Result<AstBlock, ParseError> {
        let mut body = self.parse_block()?;
        body.stmts.extend(body.tail.take().map(AstStmt::Expr));
        Ok(body)
    }

    fn parse_block(&mut self) -> Result<AstBlock, ParseError> {
        if self.depth >= MAX_PARSER_DEPTH {
            return Err(ParseError::RecursionLimitExceeded {
                context: "block".to_string(),
                span: self.current_span(),
            });
        }
        self.depth += 1;
        let res = self.with_stmt_scope(|p| p.parse_block_inner());
        self.depth = self.depth.saturating_sub(1);
        res
    }

    fn parse_block_inner(&mut self) -> Result<AstBlock, ParseError> {
        let start = self.expect(&Token::LBrace)?;
        let scope_id = self.fresh_block_scope_id();
        let mut stmts = Vec::new();
        let mut tail: Option<Box<AstExpr>> = None;

        loop {
            if matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                break;
            }

            // `val` / `var` / `let` binding statement
            if matches!(self.peek_tok(), Token::Val | Token::Var | Token::Let) {
                stmts.push(self.parse_let_stmt()?);
                continue;
            }

            // `while` statement
            if matches!(self.peek_tok(), Token::While) {
                stmts.push(self.parse_while_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `for` range loop
            if matches!(self.peek_tok(), Token::For) {
                stmts.push(self.parse_for_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `par for` parallel range loop
            if matches!(self.peek_tok(), Token::Par) && matches!(self.peek_next_tok(), Token::For) {
                stmts.push(self.parse_par_for_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `spawn { }` / `spawn(group) { }` concurrent task
            if matches!(self.peek_tok(), Token::Spawn) && self.spawn_block_follows() {
                stmts.push(self.parse_spawn_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `with <effects> { body }` effect mask block
            // Not caught here — falls through to expression parser as AstExpr::Mask,
            // so it works as a tail expression (returns a value) like `if`/`when`/`block`.

            // `handle <expr> with { ... }` effect handler block.
            //
            // Deliberately NOT captured here. It falls through to the
            // expression parser, exactly as `with <effects> { }` does three
            // lines above and for the same reason: so it can be a block's tail
            // and produce a value.
            //
            // Routing it to `parse_handle_stmt` pushed it into `stmts`
            // unconditionally, so `def run() -> str { handle { .. } with { .. } }`
            // lowered to a body that computed the value, released it, and then
            // returned nothing:
            //
            //     %1 = call_extern @echo(%0)
            //     pop_handler
            //     release %1, Str
            //     return                      <- declared `-> str`
            //
            // Callers then read an undefined value. A `handle` followed by `;`
            // is still a statement -- that is the ordinary
            // expression-statement rule, which needs no special case. See
            // known-issues #16.

            // `nursery { }` scoped concurrency block
            if matches!(self.peek_tok(), Token::Ident(name) if name == "nursery")
                && matches!(self.peek_next_tok(), Token::LBrace)
            {
                stmts.extend(self.parse_nursery_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `loop { }` / `loop label { }` statement
            if matches!(self.peek_tok(), Token::Loop)
                && (matches!(self.peek_next_tok(), Token::LBrace)
                    || (matches!(self.peek_next_tok(), Token::Ident(_))
                        && matches!(self.peek_at(2), Token::LBrace)))
            {
                stmts.push(self.parse_loop_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `defer <expr>` statement
            if matches!(self.peek_tok(), Token::Defer) && !continues_a_name(self.peek_next_tok()) {
                let start_span = self.advance().span;
                let expr = self.parse_expr()?;
                let end_span = expr.span();
                self.end_statement()?;
                stmts.push(AstStmt::Defer {
                    expr: Box::new(expr),
                    span: start_span.merge(end_span),
                });
                continue;
            }

            // `select! { msg = ch => { body }, ... default => { body } }`
            //
            // `select` is also the name of a builtin — `select(ch1, ch2)` returns
            // the index of the first ready channel. Because it is a keyword, an
            // unguarded branch here swallowed the call form too and died on the
            // missing `{`, so the builtin was unreachable from source despite
            // being implemented in the interpreter and registered in the lowerer.
            // Only the arm form (`select {` / `select! {`) is a statement.
            if matches!(self.peek_tok(), Token::Select)
                && matches!(self.peek_next_tok(), Token::LBrace | Token::Bang)
            {
                stmts.push(self.parse_select_stmt()?);
                if matches!(self.peek_tok(), Token::Semi) {
                    self.advance();
                }
                continue;
            }

            // `yield <expr>` statement
            if matches!(self.peek_tok(), Token::Yield) && !continues_a_name(self.peek_next_tok()) {
                let start = self.advance().span;
                let expr = self.parse_expr()?;
                let span = start.merge(expr.span());
                self.end_statement()?;
                stmts.push(AstStmt::Yield {
                    expr: Box::new(expr),
                    span,
                });
                continue;
            }

            // `break [label]` statement
            if matches!(self.peek_tok(), Token::Break) {
                let span = self.advance().span;
                // Optional label: `break label;` or `break;`
                let label = if matches!(self.peek_tok(), Token::Ident(_)) {
                    Some(self.expect_ident()?.name)
                } else {
                    None
                };
                self.end_statement()?;
                stmts.push(AstStmt::Break { label, span });
                continue;
            }

            // `continue [label]` statement
            if matches!(self.peek_tok(), Token::Continue) {
                let span = self.advance().span;
                let label = if matches!(self.peek_tok(), Token::Ident(_)) {
                    Some(self.expect_ident()?.name)
                } else {
                    None
                };
                self.end_statement()?;
                stmts.push(AstStmt::Continue { label, span });
                continue;
            }

            // `return [expr]` statement
            if matches!(self.peek_tok(), Token::Return) {
                let start_span = self.advance().span;
                // If the next token could start an expression, parse the return value.
                let value = if matches!(self.peek_tok(), Token::Semi | Token::RBrace | Token::Eof) {
                    None
                } else {
                    Some(Box::new(self.parse_expr()?))
                };
                let end_span = value.as_ref().map_or(start_span, |v| v.span());
                self.end_statement()?;
                stmts.push(AstStmt::Return {
                    value,
                    span: start_span.merge(end_span),
                });
                continue;
            }

            // Expression — either a statement (followed by `;`), an assignment, or the tail.
            let expr = match self.parse_expr() {
                Ok(e) => e,
                Err(e) => {
                    // Recover: record the error and skip to the next block-level
                    // token so the rest of the block can still be parsed.
                    self.errors.push(e);
                    while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                        self.advance();
                    }
                    continue;
                }
            };
            let assign_op = match self.peek_tok() {
                Token::Eq => None,
                Token::PlusEq => Some(BinOp::Add),
                Token::MinusEq => Some(BinOp::Sub),
                Token::StarEq => Some(BinOp::Mul),
                Token::SlashEq => Some(BinOp::Div),
                Token::PercentEq => Some(BinOp::Mod),
                _ => None,
            };
            if assign_op.is_some() || matches!(self.peek_tok(), Token::Eq) {
                // Assignment: lvalue = value or lvalue += value, etc.
                let start_span = expr.span();
                self.advance(); // consume '=' or '+=', etc.
                let value = self.parse_expr()?;
                let end_span = value.span();
                self.end_statement()?;
                stmts.push(AstStmt::Assign {
                    target: Box::new(expr),
                    op: assign_op,
                    value: Box::new(value),
                    span: start_span.merge(end_span),
                });
            } else if matches!(self.peek_tok(), Token::Semi) {
                self.advance(); // consume `;`
                stmts.push(AstStmt::Expr(Box::new(expr)));
            } else if matches!(
                &expr,
                AstExpr::If { .. }
                    | AstExpr::When { .. }
                    | AstExpr::Block(_)
                    | AstExpr::Mask { .. }
            ) && !matches!(self.peek_tok(), Token::RBrace | Token::Eof)
            {
                // Block-type expressions (if, when, block literal) act as implicit statements
                // when not at block end — no `;` required after their closing `}`.
                stmts.push(AstStmt::Expr(Box::new(expr)));
            } else if self.at_line_start() && !matches!(self.peek_tok(), Token::RBrace | Token::Eof)
            {
                // A line break ends the statement, as `;` would: `push(xs, 1)`
                // followed by `push(xs, 2)` on the next line is two statements.
                stmts.push(AstStmt::Expr(Box::new(expr)));
            } else if matches!(self.peek_tok(), Token::Amp) {
                return Err(self.unfinished_statement());
            } else {
                // No `;` → this is the tail expression.
                tail = Some(Box::new(expr));
                break;
            }
        }

        let end = self.expect(&Token::RBrace)?;
        Ok(AstBlock {
            scope_id,
            stmts,
            tail,
            span: start.merge(end),
        })
    }

    /// Ends a statement: at a `;`, whose span this gives, at a line break or at
    /// the end of the block.
    ///
    /// Anything else would start a second statement on the same line. Read as
    /// one, `val b = a & 3` would set `b` to `a` and drop the rest.
    pub(super) fn end_statement(&mut self) -> Result<Option<Span>, ParseError> {
        if matches!(self.peek_tok(), Token::Semi) {
            return Ok(Some(self.advance().span));
        }
        let at_end = matches!(
            self.peek_tok(),
            Token::RBrace | Token::Eof | Token::DocComment(_)
        );
        if at_end || self.at_line_start() {
            return Ok(None);
        }
        Err(self.unfinished_statement())
    }

    fn unfinished_statement(&self) -> ParseError {
        ParseError::UnexpectedToken {
            expected: END_OF_STATEMENT.to_string(),
            found: format!("{}", self.peek_tok()),
            span: self.current_span(),
        }
    }

    fn parse_let_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        let is_var = matches!(self.peek_tok(), Token::Var);
        self.advance(); // consume 'val', 'var', or 'let' (caller already checked)

        if self.at_binding_pattern() {
            return self.parse_binding_pattern(start, is_var);
        }

        // Destructuring: val (a, b, ...) = expr
        if matches!(self.peek_tok(), Token::LParen) {
            self.advance(); // consume '('
            let mut names = Vec::new();
            if !matches!(self.peek_tok(), Token::RParen) {
                names.push(self.expect_ident()?);
                while matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                    if matches!(self.peek_tok(), Token::RParen) {
                        break;
                    }
                    names.push(self.expect_ident()?);
                }
            }
            self.expect(&Token::RParen)?;
            self.expect(&Token::Eq)?;
            let init = self.parse_expr()?;
            let end = self.end_statement()?.unwrap_or(init.span());
            return Ok(AstStmt::LetTuple {
                names,
                init: Box::new(init),
                is_var,
                span: start.merge(end),
            });
        }

        let name = self.expect_ident()?;
        let ty = if matches!(self.peek_tok(), Token::Colon) {
            self.advance();
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&Token::Eq)?;
        let init = self.parse_expr()?;
        let end = self.end_statement()?.unwrap_or(init.span());
        Ok(AstStmt::Let {
            name,
            ty,
            init: Box::new(init),
            is_var,
            span: start.merge(end),
        })
    }

    // -----------------------------------------------------------------------
    // Expressions (precedence climbing)
    // -----------------------------------------------------------------------

    fn parse_expr(&mut self) -> Result<AstExpr, ParseError> {
        if self.depth >= MAX_PARSER_DEPTH {
            return Err(ParseError::RecursionLimitExceeded {
                context: "expression".to_string(),
                span: self.current_span(),
            });
        }
        self.depth += 1;
        // Skip doc comments inside expressions (only meaningful at top level).
        while matches!(self.peek_tok(), Token::DocComment(_)) {
            self.advance();
        }
        let res = self.parse_or_expr();
        self.depth = self.depth.saturating_sub(1);
        res
    }

    fn parse_or_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut lhs = self.parse_and_expr()?;
        loop {
            if !matches!(self.peek_tok(), Token::PipePipe) {
                break;
            }
            self.advance();
            let rhs = self.parse_and_expr()?;
            let span = lhs.span().merge(rhs.span());
            lhs = AstExpr::BinOp {
                op: AstBinOp::Or,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn parse_and_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut lhs = self.parse_cmp_expr()?;
        loop {
            if !matches!(self.peek_tok(), Token::AmpAmp) {
                break;
            }
            self.advance();
            let rhs = self.parse_cmp_expr()?;
            let span = lhs.span().merge(rhs.span());
            lhs = AstExpr::BinOp {
                op: AstBinOp::And,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn parse_add_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut lhs = self.parse_mul_expr()?;
        loop {
            if self.stops_before_line_start_op(self.peek_tok()) {
                break;
            }
            let op = match self.peek_tok() {
                Token::Plus => AstBinOp::Add,
                Token::Minus => AstBinOp::Sub,
                _ => break,
            };
            // Catch `i--` before unary minus can take its operand from the next line.
            if self.peek_tok() == self.peek_next_tok()
                && self.current_span().end == self.tokens[self.pos + 1].span.start
            {
                return Err(super::hints::no_postfix_operator(self.tokens, self.pos));
            }
            self.advance();
            let rhs = self.parse_mul_expr()?;
            let span = lhs.span().merge(rhs.span());
            lhs = AstExpr::BinOp {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    fn parse_mul_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut lhs = self.parse_cast_expr()?;
        loop {
            if self.stops_before_line_start_op(self.peek_tok()) {
                break;
            }
            let op = match self.peek_tok() {
                Token::Star => AstBinOp::Mul,
                Token::Slash => AstBinOp::Div,
                Token::Percent => AstBinOp::Mod,
                _ => break,
            };
            let first = self.current_span();
            self.advance();
            let second = self.current_span();
            if matches!(op, AstBinOp::Mul)
                && matches!(self.peek_tok(), Token::Star)
                && first.end.0 == second.start.0
            {
                return Err(super::hints::no_power_operator(first.merge(second)));
            }
            let rhs = self.parse_cast_expr()?;
            let span = lhs.span().merge(rhs.span());
            lhs = AstExpr::BinOp {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    /// Parses a cmp expression, then checks for a postfix `to Type` cast.
    fn parse_cast_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut expr = self.parse_unary()?;
        while matches!(self.peek_tok(), Token::To) {
            let start = expr.span();
            self.advance(); // consume 'to'
            let ty = self.parse_type()?;
            let end = ty.span();
            expr = AstExpr::Cast {
                expr: Box::new(expr),
                ty,
                span: start.merge(end),
            };
        }
        Ok(expr)
    }

    fn parse_cmp_expr(&mut self) -> Result<AstExpr, ParseError> {
        let mut lhs = self.parse_add_expr()?;
        loop {
            let op = match self.peek_tok() {
                Token::EqEq => AstBinOp::CmpEq,
                Token::NotEq => AstBinOp::CmpNe,
                Token::LtGt => AstBinOp::CmpNe, // <> as alias for !=
                Token::LAngle => AstBinOp::CmpLt,
                Token::LtEq => AstBinOp::CmpLe,
                Token::RAngle => AstBinOp::CmpGt,
                Token::GtEq => AstBinOp::CmpGe,
                _ => break,
            };
            self.advance();
            let rhs = self.parse_add_expr()?;
            let span = lhs.span().merge(rhs.span());
            lhs = AstExpr::BinOp {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                span,
            };
        }
        Ok(lhs)
    }

    /// A decimal number that only a `u64` can hold is one.
    fn u64_literal(&mut self, n: u64, span: Span) -> AstExpr {
        self.advance();
        AstExpr::Cast {
            expr: Box::new(AstExpr::IntLit {
                value: n as i64,
                // Types are kept by span: the number inside has one of its own.
                span: Span::at(span.start.0),
            }),
            ty: AstType::Scalar(AstScalarKind::U64, span),
            span,
        }
    }

    fn parse_unary(&mut self) -> Result<AstExpr, ParseError> {
        let span = self.current_span();
        if matches!(self.peek_tok(), Token::Minus) {
            self.advance();
            if matches!(self.peek_tok(), Token::TwoTo63) {
                let span = span.merge(self.current_span());
                self.advance();
                return Ok(AstExpr::IntLit {
                    value: i64::MIN,
                    span,
                });
            }
            let expr = self.parse_unary()?;
            let end = expr.span();
            return Ok(AstExpr::UnaryOp {
                op: AstUnaryOp::Neg,
                expr: Box::new(expr),
                span: span.merge(end),
            });
        }
        if matches!(self.peek_tok(), Token::Bang) {
            self.advance();
            let expr = self.parse_unary()?;
            let end = expr.span();
            return Ok(AstExpr::UnaryOp {
                op: AstUnaryOp::Not,
                expr: Box::new(expr),
                span: span.merge(end),
            });
        }
        // &expr — immutable reference (borrow)
        if matches!(self.peek_tok(), Token::Amp) {
            self.advance();
            if matches!(self.peek_tok(), Token::Ident(ref kw) if kw == "mut") {
                self.advance();
                let expr = self.parse_unary()?;
                let end = expr.span();
                return Ok(AstExpr::RefMut {
                    expr: Box::new(expr),
                    span: span.merge(end),
                });
            }
            let expr = self.parse_unary()?;
            let end = expr.span();
            return Ok(AstExpr::Ref {
                expr: Box::new(expr),
                span: span.merge(end),
            });
        }
        // *expr — dereference
        if matches!(self.peek_tok(), Token::Star) {
            self.advance();
            let expr = self.parse_unary()?;
            let end = expr.span();
            return Ok(AstExpr::Deref {
                expr: Box::new(expr),
                span: span.merge(end),
            });
        }
        // move expr — explicit ownership transfer (affine type)
        if matches!(self.peek_tok(), Token::Move) {
            self.advance();
            let expr = self.parse_unary()?;
            let end = expr.span();
            return Ok(AstExpr::Move {
                expr: Box::new(expr),
                span: span.merge(end),
            });
        }
        // unsafe { block } — syntactic sugar for future use (currently just a regular block)
        if matches!(self.peek_tok(), Token::Unsafe) {
            self.advance(); // consume 'unsafe'
            let block = self.parse_block()?;
            let end = block.span;
            return Ok(AstExpr::Unsafe {
                body: Box::new(AstExpr::Block(block)),
                span: span.merge(end),
            });
        }
        // Handle await expression
        if matches!(self.peek_tok(), Token::Await) {
            self.advance();
            let inner = self.parse_unary()?;
            let end = inner.span();
            return Ok(AstExpr::Await {
                expr: Box::new(inner),
                span: span.merge(end),
            });
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<AstExpr, ParseError> {
        let span = self.current_span();

        let expr = match self.peek_tok().clone() {
            Token::Ident(ref name) if name == "handle" && self.is_handle_stmt_at_pos() => {
                self.parse_handle_expr(span)?
            }
            tok if soft_keyword_name(&tok).is_some() => {
                let name = soft_keyword_name(&tok).unwrap_or_default().to_owned();
                self.parse_soft_keyword_expr(name)?
            }
            Token::Ident(name) => self.parse_ident_primary_expr(name)?,
            Token::IntLit(n) => {
                self.advance();
                AstExpr::IntLit { value: n, span }
            }
            Token::TwoTo63 => self.u64_literal(1 << 63, span),
            Token::BigInt(n) => self.u64_literal(n, span),
            Token::FloatLit(v) => {
                self.advance();
                AstExpr::FloatLit { value: v, span }
            }
            Token::BoolLit(b) => {
                self.advance();
                AstExpr::BoolLit { value: b, span }
            }
            Token::StringLit(s) => {
                self.advance();
                AstExpr::StringLit { value: s, span }
            }
            Token::CharLit(n) => {
                self.advance();
                AstExpr::IntLit { value: n, span }
            }
            Token::FStringLit(raw) => {
                self.advance();
                self.desugar_fstring(&raw, span)
            }
            Token::LParen => self.parse_paren_or_tuple_expr(span)?,

            Token::If => self.parse_if_expr(span)?,
            Token::LBrace => self.parse_brace_expr(span)?,
            Token::With => self.parse_with_expr(span)?,
            Token::Try => self.parse_try_expr(span)?,
            Token::Raise => self.parse_raise_expr(span)?,
            Token::LBracket => self.parse_array_lit_expr(span)?,
            Token::Pipe => self.parse_pipe_lambda_expr(span)?,
            Token::PipePipe => self.parse_zero_param_lambda_expr(span)?,

            Token::When | Token::Match => self.parse_when_expr(span)?,

            ref tok if reserved_noun(tok).is_some() => {
                let word = reserved_noun(tok).unwrap_or_default();
                let span = self.advance().span;
                self.errors.push(keyword_as_name(word, span));
                AstExpr::Ident(Ident {
                    name: word.to_owned(),
                    span,
                })
            }

            _ => {
                return Err(ParseError::UnexpectedToken {
                    expected: "expression".to_owned(),
                    found: format!("{}", self.peek_tok()),
                    span,
                });
            }
        };

        self.parse_postfix_expr(expr)
    }

    #[inline(never)]
    fn parse_handle_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let expr = self.parse_expr()?;
        self.expect(&Token::With)?;
        self.expect(&Token::LBrace)?;
        let mut arms = Vec::new();
        let return_ty = Box::new(AstType::Named("Infer".to_string(), span));
        loop {
            if matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                break;
            }
            if matches!(self.peek_tok(), Token::DocComment(_)) {
                self.advance();
                continue;
            }
            let arm_start = self.current_span();
            let effect_name = self.expect_ident()?.name;
            let mut params = Vec::new();
            if matches!(self.peek_tok(), Token::LParen) {
                self.advance();
                loop {
                    if matches!(self.peek_tok(), Token::RParen | Token::Eof) {
                        break;
                    }
                    let p = self.expect_ident()?;
                    params.push(p);
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                        continue;
                    }
                    break;
                }
                self.expect(&Token::RParen)?;
            }
            let mut resume_param = None;
            if matches!(self.peek_tok(), Token::Arrow) {
                self.advance();
                if matches!(self.peek_tok(), Token::Resume)
                    || matches!(self.peek_tok(), Token::Ident(ref name) if name == "resume")
                {
                    self.advance();
                    if matches!(self.peek_tok(), Token::LParen) {
                        self.advance();
                        let rp = self.expect_ident()?;
                        self.expect(&Token::RParen)?;
                        resume_param = Some(rp);
                    }
                } else {
                    return Err(ParseError::UnexpectedToken {
                        expected: "'resume'".to_owned(),
                        found: format!("{}", self.peek_tok()),
                        span: self.current_span(),
                    });
                }
            }
            self.expect(&Token::FatArrow)?;
            let body = self.parse_expr()?;
            let arm_end = body.span();
            arms.push(AstHandlerArm {
                effect_name,
                params,
                resume_param,
                body: Box::new(body),
                span: arm_start.merge(arm_end),
            });
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
                continue;
            }
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstExpr::Handle {
            expr: Box::new(expr),
            arms,
            return_ty,
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_soft_keyword_expr(&mut self, name: String) -> Result<AstExpr, ParseError> {
        let ident_span = self.advance().span;
        let callee = Ident {
            name,
            span: ident_span,
        };
        if matches!(self.peek_tok(), Token::LParen) {
            self.advance();
            let (args, named_args) = self.parse_call_args()?;
            let end = self.expect(&Token::RParen)?;
            Ok(AstExpr::Call {
                callee,
                args,
                named_args,
                span: ident_span.merge(end),
            })
        } else {
            Ok(AstExpr::Ident(callee))
        }
    }

    /// An expression with a block after it.
    fn parse_head(&mut self) -> Result<AstExpr, ParseError> {
        let outer = self.head.replace(self.pos);
        let expr = self.parse_expr();
        self.head = outer;
        expr
    }

    fn is_struct_lit_start(&self) -> bool {
        matches!(self.peek_tok(), Token::LBrace)
            && ((matches!(self.peek_next_tok(), Token::RBrace)
                && !is_empty_block(self.tokens, self.head, self.pos))
                || matches!(self.peek_next_tok(), Token::DotDot)
                || ((matches!(self.peek_next_tok(), Token::Ident(_))
                    || soft_keyword_name(self.peek_next_tok()).is_some())
                    && matches!(self.peek_at(2), Token::Colon)))
    }

    #[inline(never)]
    fn parse_struct_lit_body(&mut self) -> Result<StructLitBody, ParseError> {
        self.advance(); // consume '{'
        let mut spread = None;
        if matches!(self.peek_tok(), Token::DotDot) {
            self.advance();
            spread = Some(Box::new(self.parse_expr()?));
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        let mut fields = Vec::new();
        let mut field_spans = Vec::new();
        while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
            let field_name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let val = self.parse_expr()?;
            field_spans.push(field_name.span);
            fields.push((field_name.name, val));
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        let end = self.expect(&Token::RBrace)?;
        Ok((fields, field_spans, spread, end))
    }

    #[inline(never)]
    fn parse_ident_primary_expr(&mut self, name: String) -> Result<AstExpr, ParseError> {
        let ident_span = self.advance().span;
        let ident = Ident {
            name: name.clone(),
            span: ident_span,
        };
        if self.is_struct_lit_start() {
            let (fields, field_spans, spread, end) = self.parse_struct_lit_body()?;
            Ok(AstExpr::StructLit {
                name,
                fields,
                field_spans,
                spread,
                span: ident_span.merge(end),
            })
        } else if matches!(self.peek_tok(), Token::Bang)
            && matches!(self.peek_next_tok(), Token::LParen)
        {
            self.advance();
            self.advance();
            let (args, end) = self.with_expr_group(|p| {
                let mut args = Vec::new();
                while !matches!(p.peek_tok(), Token::RParen | Token::Eof) {
                    args.push(p.parse_expr()?);
                    if matches!(p.peek_tok(), Token::Comma) {
                        p.advance();
                    } else {
                        break;
                    }
                }
                let end = p.expect(&Token::RParen)?;
                Ok::<_, ParseError>((args, end))
            })?;
            Ok(AstExpr::MacroCall {
                name: ident,
                args,
                span: ident_span.merge(end),
            })
        } else if matches!(self.peek_tok(), Token::LParen) && !self.at_line_start() {
            self.advance();
            let (mut args, named_args) = self.parse_call_args()?;
            let end = self.expect(&Token::RParen)?;
            if ident.name == "assert" && args.len() == 1 && named_args.is_empty() {
                if let Some(message) = self.assert_location(ident_span, &args[0]) {
                    args.push(AstExpr::StringLit {
                        value: message,
                        span: ident_span,
                    });
                }
            }
            Ok(AstExpr::Call {
                callee: ident,
                args,
                named_args,
                span: ident_span.merge(end),
            })
        } else {
            Ok(AstExpr::Ident(ident))
        }
    }

    #[inline(never)]
    fn parse_paren_or_tuple_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        // `()`, the one value of `unit`.
        if matches!(self.peek_tok(), Token::RParen) {
            let end = self.current_span();
            self.advance();
            return Ok(AstExpr::Tuple {
                elements: Vec::new(),
                span: span.merge(end),
            });
        }
        self.with_expr_group(|p| {
            let first = p.parse_expr()?;
            if matches!(p.peek_tok(), Token::Comma) {
                let mut elements = vec![first];
                while matches!(p.peek_tok(), Token::Comma) {
                    p.advance();
                    if matches!(p.peek_tok(), Token::RParen) {
                        break;
                    }
                    elements.push(p.parse_expr()?);
                }
                let end = p.expect(&Token::RParen)?;
                Ok(AstExpr::Tuple {
                    elements,
                    span: span.merge(end),
                })
            } else {
                p.expect(&Token::RParen)?;
                Ok(first)
            }
        })
    }

    #[inline(never)]
    fn parse_if_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        if matches!(self.peek_tok(), Token::Let) {
            self.parse_if_let_expr(span)
        } else {
            let cond = self.parse_head()?;
            let then_block = self.parse_block()?;
            let (else_block, end_span) = self.parse_else_branch(then_block.span)?;
            Ok(AstExpr::If {
                cond: Box::new(cond),
                then_block,
                else_block,
                span: span.merge(end_span),
            })
        }
    }

    #[inline(never)]
    fn parse_if_let_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance(); // consume 'let'
        let (pattern, pat_span) = self.parse_pattern_at()?;
        self.expect(&Token::Eq)?;
        let scrutinee = self.parse_head()?;
        let mut then_block = self.parse_block()?;
        let (else_block, end_span) = self.parse_else_branch(then_block.span)?;
        // With no `else` there is no value, whatever the last expression is.
        let else_block = else_block.unwrap_or_else(|| {
            let last = then_block.tail.take().map(AstStmt::Expr);
            then_block.stmts.extend(last);
            AstBlock {
                scope_id: 0,
                stmts: vec![],
                tail: None,
                span: then_block.span,
            }
        });
        let when_span = span.merge(end_span);
        let mut arms = Vec::new();
        let then_tail = AstExpr::Block(AstBlock {
            scope_id: 0,
            stmts: vec![],
            tail: Some(Box::new(AstExpr::Block(then_block))),
            span: when_span,
        });
        arms.push(AstWhenArm::new(pattern, then_tail, pat_span, pat_span));
        arms.push(AstWhenArm::new(
            AstWhenPattern::Wildcard,
            AstExpr::Block(else_block),
            when_span,
            when_span,
        ));
        Ok(AstExpr::When {
            scrutinee: Box::new(scrutinee),
            arms: self.nested.settle(arms),
            span: when_span,
        })
    }

    fn parse_else_branch(
        &mut self,
        then_span: Span,
    ) -> Result<(Option<AstBlock>, Span), ParseError> {
        if !matches!(self.peek_tok(), Token::Else) {
            return Ok((None, then_span));
        }
        self.advance();
        if matches!(self.peek_tok(), Token::If) {
            let elif_span_start = self.current_span();
            let elif_expr = self.parse_primary()?;
            let elif_span = elif_expr.span();
            let eb = AstBlock {
                scope_id: 0,
                stmts: vec![],
                tail: Some(Box::new(elif_expr)),
                span: elif_span_start.merge(elif_span),
            };
            let es = eb.span;
            Ok((Some(eb), es))
        } else {
            let eb = self.parse_block()?;
            let es = eb.span;
            Ok((Some(eb), es))
        }
    }

    #[inline(never)]
    fn parse_brace_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        let is_map = matches!(
            self.peek_at(1),
            Token::StringLit(_) | Token::IntLit(_) | Token::Ident(_)
        ) && matches!(self.peek_at(2), Token::Colon);
        if is_map {
            self.advance();
            let mut entries = Vec::new();
            if !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                loop {
                    let key = self.parse_expr()?;
                    self.expect(&Token::Colon)?;
                    let value = self.parse_expr()?;
                    entries.push((key, value));
                    if matches!(self.peek_tok(), Token::Comma) {
                        self.advance();
                        if matches!(self.peek_tok(), Token::RBrace) {
                            break;
                        }
                        continue;
                    }
                    break;
                }
            }
            let end = self.expect(&Token::RBrace)?;
            Ok(AstExpr::MapLiteral {
                entries,
                span: span.merge(end),
            })
        } else {
            Ok(AstExpr::Block(self.parse_block()?))
        }
    }

    #[inline(never)]
    fn parse_with_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let mut effects = Vec::new();
        loop {
            let name = self.expect_ident()?.name;
            effects.push(name);
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
                continue;
            }
            break;
        }
        let body = self.parse_block()?;
        let end = body.span;
        Ok(AstExpr::Mask {
            effects,
            body,
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_try_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let body = self.parse_block()?;
        self.expect(&Token::Catch)?;
        let catch_param = self.expect_ident()?.name;
        let catch_body = self.parse_block()?;
        let end = catch_body.span;
        Ok(AstExpr::TryCatch {
            body: Box::new(AstExpr::Block(body)),
            catch_param,
            catch_body: Box::new(AstExpr::Block(catch_body)),
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_raise_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let effect_name = self.expect_ident()?.name;
        let args = if matches!(self.peek_tok(), Token::LParen) {
            self.advance();
            self.with_expr_group(|p| {
                let mut args = Vec::new();
                if !matches!(p.peek_tok(), Token::RParen) {
                    args.push(p.parse_expr()?);
                    while matches!(p.peek_tok(), Token::Comma) {
                        p.advance();
                        if matches!(p.peek_tok(), Token::RParen) {
                            break;
                        }
                        args.push(p.parse_expr()?);
                    }
                }
                p.expect(&Token::RParen)?;
                Ok::<_, ParseError>(args)
            })?
        } else {
            Vec::new()
        };
        Ok(AstExpr::Raise {
            effect_name,
            args,
            span,
        })
    }

    #[inline(never)]
    fn parse_array_lit_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let (elems, end) = self.with_expr_group(|p| {
            let mut elems = Vec::new();
            if !matches!(p.peek_tok(), Token::RBracket) {
                elems.push(p.parse_expr()?);
                while matches!(p.peek_tok(), Token::Comma) {
                    p.advance();
                    if matches!(p.peek_tok(), Token::RBracket) {
                        break;
                    }
                    elems.push(p.parse_expr()?);
                }
            }
            let end = p.expect(&Token::RBracket)?;
            Ok::<_, ParseError>((elems, end))
        })?;
        // `[]` is an empty list: an array of no elements has no type.
        if elems.is_empty() {
            let span = span.merge(end);
            return Ok(AstExpr::Call {
                callee: Ident {
                    name: "list".to_owned(),
                    span,
                },
                args: Vec::new(),
                named_args: Vec::new(),
                span,
            });
        }
        Ok(AstExpr::ArrayLit {
            elems,
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_pipe_lambda_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let mut params = Vec::new();
        while !matches!(self.peek_tok(), Token::Pipe | Token::Eof) {
            let name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let ty = self.parse_type()?;
            params.push(AstParam {
                name,
                ty,
                default: None,
            });
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        self.expect(&Token::Pipe)?;
        let body = self.parse_expr()?;
        let end = body.span();
        Ok(AstExpr::Lambda {
            params,
            body: Box::new(body),
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_zero_param_lambda_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let body = self.parse_expr()?;
        let end = body.span();
        Ok(AstExpr::Lambda {
            params: Vec::new(),
            body: Box::new(body),
            span: span.merge(end),
        })
    }

    #[inline(never)]
    fn parse_when_expr(&mut self, span: Span) -> Result<AstExpr, ParseError> {
        self.advance();
        let scrutinee = self.parse_head()?;
        self.expect(&Token::LBrace)?;
        let mut arms = Vec::new();
        while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
            let arm_start = self.current_span();
            let (pattern, pattern_span) = self.parse_pattern_at()?;
            let guard = if matches!(self.peek_tok(), Token::If) {
                self.advance();
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect(&Token::FatArrow)?;
            let body = self.parse_expr()?;
            let arm_end = body.span();
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
            arms.push(AstWhenArm {
                guard,
                ..AstWhenArm::new(pattern, body, pattern_span, arm_start.merge(arm_end))
            });
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstExpr::When {
            scrutinee: Box::new(scrutinee),
            arms: self.nested.settle(arms),
            span: span.merge(end),
        })
    }

    fn parse_postfix_expr(&mut self, mut expr: AstExpr) -> Result<AstExpr, ParseError> {
        loop {
            if matches!(self.peek_tok(), Token::LBracket) && !self.at_line_start() {
                expr = self.parse_postfix_index(expr)?;
            } else if matches!(self.peek_tok(), Token::LParen) && !self.at_line_start() {
                expr = self.parse_postfix_call(expr)?;
            } else if matches!(self.peek_tok(), Token::Dot) {
                expr = self.parse_postfix_dot(expr)?;
            } else if matches!(self.peek_tok(), Token::QuestionQuestion) {
                expr = self.parse_postfix_null_coal(expr)?;
            } else if matches!(self.peek_tok(), Token::Question) {
                let end = self.advance().span;
                let start = expr.span();
                expr = AstExpr::Try {
                    expr: Box::new(expr),
                    span: start.merge(end),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    /// `make(3)(4)`, `fs[0](x)`, `(|x: i64| x * 2)(21)`: call the value an
    /// expression produces (#146).
    ///
    /// A call names its callee, a function or a closure held in a local, so
    /// the value is bound to a fresh local and called by that name:
    /// `{ val __callee_N = make(3); __callee_N(4) }`. Before this the `(4)`
    /// was left over and parsed as the next statement, so
    /// `val r = make(3)(4)` bound the closure and dropped the call.
    ///
    /// A `(` that starts a line still begins a new expression, as with `[`.
    #[inline(never)]
    fn parse_postfix_call(&mut self, callee: AstExpr) -> Result<AstExpr, ParseError> {
        let start = callee.span();
        let open = self.advance().span;
        let (args, named_args) = self.parse_call_args()?;
        let end = self.expect(&Token::RParen)?;
        let span = start.merge(end);
        let callee = match callee {
            // `(f)(x)`.
            AstExpr::Ident(callee) => {
                return Ok(AstExpr::Call {
                    callee,
                    args,
                    named_args,
                    span,
                });
            }
            // Calling a closure that a record or a list holds leaves it there.
            place @ (AstExpr::FieldAccess { .. }
            | AstExpr::TupleIndex { .. }
            | AstExpr::Index { .. }
            | AstExpr::Deref { .. }) => AstExpr::Ref {
                expr: Box::new(place),
                span: start,
            },
            made => made,
        };
        let name = Ident {
            name: format!("{POSTFIX_CALLEE_PREFIX}{}", open.start.0),
            span: start,
        };
        Ok(AstExpr::Block(AstBlock {
            scope_id: 0,
            stmts: vec![AstStmt::Let {
                name: name.clone(),
                ty: None,
                init: Box::new(callee),
                is_var: false,
                span: start,
            }],
            tail: Some(Box::new(AstExpr::Call {
                callee: name,
                args,
                named_args,
                span,
            })),
            span,
        }))
    }

    #[inline(never)]
    fn parse_postfix_index(&mut self, base: AstExpr) -> Result<AstExpr, ParseError> {
        let start = base.span();
        self.advance();
        let (indices, end) = self.with_expr_group(|p| {
            let mut indices = Vec::new();
            if !matches!(p.peek_tok(), Token::RBracket) {
                indices.push(p.parse_expr()?);
                while matches!(p.peek_tok(), Token::Comma) {
                    p.advance();
                    if matches!(p.peek_tok(), Token::RBracket) {
                        break;
                    }
                    indices.push(p.parse_expr()?);
                }
            }
            let end = p.expect(&Token::RBracket)?;
            Ok::<_, ParseError>((indices, end))
        })?;
        Ok(AstExpr::Index {
            base: Box::new(base),
            indices,
            span: start.merge(end),
        })
    }

    #[inline(never)]
    fn parse_postfix_dot(&mut self, base: AstExpr) -> Result<AstExpr, ParseError> {
        let start = base.span();
        self.advance();
        if let Token::IntLit(n) = self.peek_tok().clone() {
            let end = self.advance().span;
            return Ok(AstExpr::TupleIndex {
                base: Box::new(base),
                // No tuple is that long, and larger numbers mean something else.
                index: (n as usize).min(super::ast::PAYLOAD - 1),
                span: start.merge(end),
            });
        }
        let field = self.expect_ident()?;
        // A `(` that starts a line begins a new expression here too, as after
        // a name: `x = r.field` followed by a line `(a, b)` is an assignment
        // and then a tuple, not the method call `r.field(a, b)`.
        if matches!(self.peek_tok(), Token::LParen) && !self.at_line_start() {
            self.advance();
            let (mut args, named_args) = self.parse_call_args()?;
            let end = self.expect(&Token::RParen)?;
            let (names, named): (Vec<_>, Vec<_>) = named_args.into_iter().unzip();
            args.extend(named);
            return Ok(AstExpr::MethodCall {
                base: Box::new(base),
                method: field.name,
                args,
                names,
                span: start.merge(end),
            });
        }
        let end = field.span;
        if self.is_struct_lit_start() {
            let (fields, field_spans, spread, end_brace) = self.parse_struct_lit_body()?;
            if let AstExpr::Ident(ref base_ident) = base {
                return Ok(AstExpr::StructLit {
                    name: format!("{}__{}", base_ident.name, field.name),
                    fields,
                    field_spans,
                    spread,
                    span: start.merge(end_brace),
                });
            }
        }
        Ok(AstExpr::FieldAccess {
            base: Box::new(base),
            field: field.name,
            span: start.merge(end),
        })
    }

    #[inline(never)]
    fn parse_postfix_null_coal(&mut self, base: AstExpr) -> Result<AstExpr, ParseError> {
        let start = base.span();
        self.advance();
        let default_expr = self.parse_expr()?;
        let end = default_expr.span();
        Ok(AstExpr::NullCoal {
            expr: Box::new(base),
            default: Box::new(default_expr),
            span: start.merge(end),
        })
    }

    fn parse_while_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::While)?;
        // Optional label: `while label cond { body }`
        // A label is an Ident followed by another Ident (the condition start),
        // disambiguating from `while cond_expr { body }` where the cond starts
        // with an Ident followed by an operator or block.
        let label = if matches!(self.peek_tok(), Token::Ident(_))
            && matches!(self.peek_next_tok(), Token::Ident(_))
        {
            Some(self.expect_ident()?.name)
        } else {
            None
        };
        // Check for `while let pattern = expr { body }`
        if matches!(self.peek_tok(), Token::Let) {
            self.advance(); // consume 'let'
            let (pattern, pat_span) = self.parse_pattern_at()?;
            self.expect(&Token::Eq)?; // consume '='
            let scrutinee = self.parse_head()?;
            let body = self.parse_loop_body()?;
            let span = start.merge(body.span);
            // Desugar to `loop { when scrutinee { pattern => body, _ => { break } } }`
            let break_stmt = AstStmt::Break {
                label: label.clone(),
                span,
            };
            let break_block = AstBlock {
                scope_id: 0,
                stmts: vec![break_stmt],
                tail: None,
                span,
            };
            let body = AstExpr::Block(AstBlock {
                scope_id: 0,
                stmts: vec![],
                tail: Some(Box::new(AstExpr::Block(body))),
                span,
            });
            let when_arms = vec![
                AstWhenArm::new(pattern, body, pat_span, span),
                AstWhenArm::new(
                    AstWhenPattern::Wildcard,
                    AstExpr::Block(break_block),
                    span,
                    span,
                ),
            ];
            let when_expr = AstExpr::When {
                scrutinee: Box::new(scrutinee),
                arms: self.nested.settle(when_arms),
                span,
            };
            let loop_body = AstBlock {
                scope_id: 0,
                stmts: vec![],
                tail: Some(Box::new(when_expr)),
                span,
            };
            Ok(AstStmt::Loop {
                label,
                body: loop_body,
                span,
            })
        } else {
            let cond = self.parse_head()?;
            let body = self.parse_loop_body()?;
            let span = start.merge(body.span);
            Ok(AstStmt::While {
                label,
                cond: Box::new(cond),
                body,
                span,
            })
        }
    }

    fn parse_for_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::For)?;
        // Optional label: `for label var in ...`. `for some(x) in ...` has none.
        let wraps = |name: &String| matches!(name.as_str(), "some" | "ok" | "err");
        let label = if matches!(self.peek_tok(), Token::Ident(_))
            && !matches!(self.peek_next_tok(), Token::In)
        {
            let wrapped = matches!(self.peek_next_tok(), Token::LParen)
                && matches!(self.peek_tok(), Token::Ident(name) if wraps(name));
            if !wrapped && matches!(self.peek_next_tok(), Token::Ident(_) | Token::LParen) {
                Some(self.expect_ident()?.name)
            } else {
                None
            }
        } else {
            None
        };
        // `for (a, b) in xs { .. }` is
        // `for item in xs { when item { (a, b) => { .. } } }`: the names stand
        // for the parts of the element, which stays where it is.
        if matches!(self.peek_tok(), Token::LParen) || self.at_binding_pattern() {
            let names_only = matches!(self.peek_tok(), Token::LParen) && !self.at_binding_pattern();
            let (pattern, pattern_span) = match names_only {
                true => self.parse_names_pattern()?,
                false => self.parse_pattern_at()?,
            };
            self.expect(&Token::In)?;
            let iter = Box::new(self.parse_head()?);
            let body = self.parse_loop_body()?;
            let span = start.merge(body.span);
            let body_span = body.span;
            let item = Ident {
                name: format!("__item_{}", start.start.0),
                span: pattern_span,
            };
            let mut arms = Vec::new();
            let otherwise = (!self.nested.always_fits(&pattern))
                .then(|| self.unfitting_pattern(&pattern, "for", pattern_span));
            let body = AstExpr::Block(body);
            arms.push(AstWhenArm::new(pattern, body, pattern_span, body_span));
            arms.extend(otherwise);
            if !names_only {
                arms = self.nested.settle(arms);
            }
            let parts_of_item = AstExpr::When {
                scrutinee: Box::new(AstExpr::Ident(item.clone())),
                arms,
                span: pattern_span.merge(body_span),
            };
            return Ok(AstStmt::ForEach {
                label,
                var: item,
                iter,
                body: AstBlock {
                    scope_id: self.fresh_block_scope_id(),
                    stmts: vec![AstStmt::Expr(Box::new(parts_of_item))],
                    tail: None,
                    span: body_span,
                },
                span,
            });
        }
        let var = self.expect_ident()?;
        self.expect(&Token::In)?;
        let iter_expr = self.parse_head()?;
        // If the next token is `..` or `..=`, it's a range loop; otherwise it's a foreach loop.
        let range_inclusive = matches!(self.peek_tok(), Token::DotDotEq);
        if matches!(self.peek_tok(), Token::DotDot) || range_inclusive {
            if range_inclusive {
                self.expect(&Token::DotDotEq)?;
            } else {
                self.expect(&Token::DotDot)?;
            }
            let range_end = self.parse_head()?;
            // Optional `by step`
            let step = if matches!(self.peek_tok(), Token::By) {
                self.advance(); // consume 'by'
                Some(Box::new(self.parse_head()?))
            } else {
                None
            };
            let body = self.parse_loop_body()?;
            let span = start.merge(body.span);
            Ok(AstStmt::ForRange {
                label,
                var,
                start: Box::new(iter_expr),
                end: Box::new(range_end),
                inclusive: range_inclusive,
                step,
                body,
                span,
            })
        } else {
            let body = self.parse_loop_body()?;
            let span = start.merge(body.span);
            Ok(AstStmt::ForEach {
                label,
                var,
                iter: Box::new(iter_expr),
                body,
                span,
            })
        }
    }

    /// `(a, b)`, where each name is new.
    fn parse_names_pattern(&mut self) -> Result<(AstWhenPattern, Span), ParseError> {
        let start = self.current_span();
        self.expect(&Token::LParen)?;
        let mut parts = Vec::new();
        while !matches!(self.peek_tok(), Token::RParen) {
            let name = self.expect_ident()?;
            // `name @ _` is always a new name, also where a variant has it.
            parts.push(match name.name.as_str() {
                "_" => AstWhenPattern::Wildcard,
                _ => AstWhenPattern::Binding {
                    name: name.name,
                    pattern: Box::new(AstWhenPattern::Wildcard),
                    span: name.span,
                },
            });
            if !matches!(self.peek_tok(), Token::Comma) {
                break;
            }
            self.advance();
        }
        let span = start.merge(self.current_span());
        self.expect(&Token::RParen)?;
        Ok((AstWhenPattern::Tuple(parts), span))
    }

    fn parse_loop_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Loop)?;
        // Optional label: `loop label { body }`
        let label = if matches!(self.peek_tok(), Token::Ident(_))
            && matches!(self.peek_next_tok(), Token::LBrace)
        {
            Some(self.expect_ident()?.name)
        } else {
            None
        };
        let body = self.parse_loop_body()?;
        let span = start.merge(body.span);
        Ok(AstStmt::Loop { label, body, span })
    }

    fn parse_spawn_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Spawn)?;
        // Check for optional group: `spawn(group_expr) { body }`
        let group = if matches!(self.peek_tok(), Token::LParen) {
            self.expect(&Token::LParen)?;
            let expr = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            Some(Box::new(expr))
        } else {
            None
        };
        let block = self.parse_block()?;
        let span = start.merge(block.span);
        // Collect stmts, and if the block has a tail expression, append it as a statement too.
        let mut body = block.stmts;
        if let Some(tail) = block.tail {
            body.push(AstStmt::Expr(tail));
        }
        Ok(AstStmt::Spawn { body, span, group })
    }

    /// Parse `select! { msg = ch => { body }, ... default => { body } }`
    /// The `!` is optional — IRIS doesn't have macros, treat it as syntactic sugar.
    fn parse_select_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Select)?;
        // Optional `!` — not a real macro, just syntax sugar
        if matches!(self.peek_tok(), Token::Bang) {
            self.advance();
        }
        self.expect(&Token::LBrace)?;
        let mut arms = Vec::new();
        let mut default_body = None;
        loop {
            if matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                break;
            }
            let arm_start = self.current_span();
            // Check for `default => { body }`
            if matches!(self.peek_tok(), Token::Ident(ref name) if name == "default") {
                self.advance(); // consume "default"
                self.expect(&Token::FatArrow)?;
                let body = self.parse_block()?;
                default_body = Some(Box::new(body));
                // optional comma
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                }
                continue;
            }
            // Regular arm: `binding = channel_expr => { body }`
            let binding = self.expect_ident()?.name;
            self.expect(&Token::Eq)?;
            let channel = self.parse_expr()?;
            self.expect(&Token::FatArrow)?;
            let body = self.parse_block()?;
            let span = arm_start.merge(body.span);
            arms.push(SelectArm {
                channel,
                binding,
                body,
                span,
            });
            if matches!(self.peek_tok(), Token::Comma) {
                self.advance();
            }
        }
        let end = self.expect(&Token::RBrace)?;
        Ok(AstStmt::Select {
            arms,
            default: default_body,
            span: start.merge(end),
        })
    }

    fn parse_nursery_stmt(&mut self) -> Result<Vec<AstStmt>, ParseError> {
        let start = self.current_span();
        self.advance(); // consume 'nursery'
        let tg_var_name = format!("__nursery_tg_{}", start.start.0);
        let tg_ident = Ident {
            name: tg_var_name,
            span: start,
        };
        let tg_call = AstExpr::Call {
            callee: Ident {
                name: "task_group".into(),
                span: start,
            },
            args: Vec::new(),
            named_args: vec![],
            span: start,
        };
        let init_stmt = AstStmt::Let {
            name: tg_ident.clone(),
            ty: None,
            init: Box::new(tg_call),
            is_var: false,
            span: start,
        };
        let block = self.parse_block()?;
        let mut expanded_stmts = vec![init_stmt];
        for mut stmt in block.stmts {
            if let AstStmt::Spawn { ref mut group, .. } = stmt {
                if group.is_none() {
                    *group = Some(Box::new(AstExpr::Ident(tg_ident.clone())));
                }
            }
            expanded_stmts.push(stmt);
        }
        if let Some(tail) = block.tail {
            expanded_stmts.push(AstStmt::Expr(tail));
        }
        let join_call = AstExpr::Call {
            callee: Ident {
                name: "task_group_join".into(),
                span: start,
            },
            args: vec![AstExpr::Ident(tg_ident)],
            named_args: vec![],
            span: block.span,
        };
        expanded_stmts.push(AstStmt::Expr(Box::new(join_call)));
        Ok(expanded_stmts)
    }

    fn parse_par_for_stmt(&mut self) -> Result<AstStmt, ParseError> {
        let start = self.current_span();
        self.expect(&Token::Par)?;
        self.expect(&Token::For)?;
        let var = self.expect_ident()?;
        self.expect(&Token::In)?;
        let range_start = self.parse_expr()?;
        let inclusive = matches!(self.peek_tok(), Token::DotDotEq);
        if inclusive {
            self.expect(&Token::DotDotEq)?;
        } else {
            self.expect(&Token::DotDot)?;
        }
        let range_end = self.parse_head()?;
        let body = self.parse_loop_body()?;
        let span = start.merge(body.span);
        Ok(AstStmt::ParFor {
            label: None,
            var,
            start: Box::new(range_start),
            end: Box::new(range_end),
            inclusive,
            body,
            span,
        })
    }

    /// Parse optional selective import items: `.{name1, name2}`
    /// Returns Some(items) if found, None otherwise.
    fn parse_selective_items(&mut self) -> Option<Vec<String>> {
        if matches!(self.peek_tok(), Token::Dot) && matches!(self.peek_next_tok(), Token::LBrace) {
            self.advance(); // consume '.'
            self.advance(); // consume '{'
            let mut items = Vec::new();
            while !matches!(self.peek_tok(), Token::RBrace | Token::Eof) {
                if let Ok(ident) = self.expect_ident() {
                    items.push(ident.name);
                } else {
                    break;
                }
                if matches!(self.peek_tok(), Token::Comma) {
                    self.advance();
                }
            }
            let _ = self.expect(&Token::RBrace);
            Some(items)
        } else if matches!(self.peek_tok(), Token::Dot)
            && matches!(self.peek_next_tok(), Token::Star)
        {
            self.advance(); // consume '.'
            self.advance(); // consume '*'
            Some(vec!["*".to_string()])
        } else {
            None
        }
    }

    fn parse_call_args(&mut self) -> Result<ParsedCallArgs, ParseError> {
        self.with_expr_group(|p| {
            let mut args = Vec::new();
            let mut named_args = Vec::new();
            if matches!(p.peek_tok(), Token::RParen) {
                return Ok((args, named_args));
            }
            // Parse first argument: either named (`name = expr`), splat (`..expr`), or regular expr
            p.parse_one_call_arg(&mut args, &mut named_args)?;
            while matches!(p.peek_tok(), Token::Comma) {
                p.advance();
                if matches!(p.peek_tok(), Token::RParen) {
                    break;
                }
                p.parse_one_call_arg(&mut args, &mut named_args)?;
            }
            Ok((args, named_args))
        })
    }

    fn parse_one_call_arg(
        &mut self,
        args: &mut Vec<AstExpr>,
        named_args: &mut Vec<(String, AstExpr)>,
    ) -> Result<(), ParseError> {
        // Splat syntax: `..expr`
        if matches!(self.peek_tok(), Token::DotDot) {
            let span = self.current_span();
            self.advance(); // consume '..'
            let expr = self.parse_expr()?;
            args.push(AstExpr::Splat {
                expr: Box::new(expr),
                span,
            });
            return Ok(());
        }
        // Named argument: `name = expr`, the name being any a parameter can
        // have (`by = 2`).
        let named = matches!(self.peek_tok(), Token::Ident(_))
            || soft_keyword_name(self.peek_tok()).is_some();
        if named && self.peek_at(1) == &Token::Eq && self.peek_at(2) != &Token::Eq {
            let name = self.expect_ident()?.name;
            self.advance(); // consume '='
            let val = self.parse_expr()?;
            named_args.push((name, val));
            return Ok(());
        }
        // Regular expression
        args.push(self.parse_expr()?);
        Ok(())
    }

    /// Parse a sub-pattern inside a tuple pattern: wildcard, int/bool literal, or ident binding.
    /// Desugar `f"Hello {name}! You are {age} years old."` into nested `concat` calls.
    /// Supports full expressions inside `{...}` with optional type ascription `{expr: Type}`.
    /// Each placeholder is wrapped with `to_str(expr)` so any type can be interpolated.
    ///
    /// `raw` is the literal's text as written, escapes included (`lex_fstring`):
    /// each part is unescaped here, and each expression is lexed at its own
    /// position in the file, so an error inside `{...}` points there.
    fn desugar_fstring(&mut self, raw: &str, span: Span) -> AstExpr {
        // Split raw into alternating text/expr parts.
        #[derive(Debug)]
        enum Part {
            Text(String),
            Expr {
                expr_str: String,
                /// Where the expression starts in the file.
                at: u32,
                /// `{..}`, braces included: the `to_str` call's span, so it
                /// is not the expression's own (they have different types).
                braces: Span,
                /// The expression and its type ascription: the cast's span.
                ascribed: Span,
                ty_annotation: Option<AstType>,
                spec: Option<FormatSpec>,
            },
        }
        fn unescape(s: &str) -> String {
            let mut out = String::with_capacity(s.len());
            let mut chars = s.chars();
            while let Some(c) = chars.next() {
                if c != '\\' {
                    out.push(c);
                    continue;
                }
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    // `\u{e9}`, which the lexer has checked.
                    Some('u') => {
                        let digits: String = chars.by_ref().take_while(|c| *c != '}').collect();
                        let number = u32::from_str_radix(digits.trim_start_matches('{'), 16);
                        out.extend(number.ok().and_then(char::from_u32));
                    }
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            }
            out
        }
        // The content starts after `f"`.
        let content_start = span.start.0 + 2;
        let mut parts: Vec<Part> = Vec::new();
        let mut cur = String::new();
        let mut chars = raw.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                // The braces of `\u{e9}` hold no expression.
                cur.push(c);
                let escaped = chars.next().map(|(_, c)| c);
                cur.extend(escaped);
                if escaped == Some('u') {
                    for (_, c) in chars.by_ref() {
                        cur.push(c);
                        if c == '}' {
                            break;
                        }
                    }
                }
            } else if c == '{' {
                if !cur.is_empty() {
                    parts.push(Part::Text(unescape(&cur)));
                    cur.clear();
                }
                let open = i + 1;
                let mut close = raw.len();
                // Braces of the expression's own, as in `{if a { 1 } else { 2 }}`,
                // and those in a text `\"..\"`, which are only letters.
                let mut depth = 0;
                let mut inner_text = false;
                while let Some((j, ic)) = chars.next() {
                    match ic {
                        '\\' => {
                            if chars.next().is_some_and(|(_, c)| c == '"') {
                                inner_text = !inner_text;
                            }
                        }
                        _ if inner_text => {}
                        '{' => depth += 1,
                        '}' if depth == 0 => {
                            close = j;
                            break;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                let verbatim = &raw[open..close];
                let leading = verbatim.len() - verbatim.trim_start().len();
                let at = content_start + (open + leading) as u32;
                let braces = Span::new(
                    content_start + i as u32,
                    content_start + (close + 1).min(raw.len()) as u32,
                );
                let ascribed = Span::new(
                    at,
                    content_start + (open + leading + verbatim.trim().len()) as u32,
                );
                let expr_content = unescape(verbatim.trim());
                let expr_content = expr_content.as_str();
                if !expr_content.is_empty() {
                    // What follows a `:` outside any bracket or string: a type
                    // (`{xs: list<i64>}`) or a format (`{x:.2f}`).
                    let mut spec = None;
                    let (expr_str, ty_annotation) = match top_level_colon(expr_content) {
                        None => (expr_content.to_string(), None),
                        Some(colon_pos) => {
                            let before_colon = expr_content[..colon_pos].trim();
                            let after_raw = &expr_content[colon_pos + 1..];
                            let after_colon = after_raw.trim();
                            // Where it starts in the file (exact when the
                            // expression before it has no escapes).
                            let type_at = at
                                + (colon_pos + 1 + after_raw.len() - after_raw.trim_start().len())
                                    as u32;
                            let is_type = after_colon.starts_with(char::is_uppercase)
                                || [
                                    "list<", "map<", "option<", "result<", "tensor<", "chan<",
                                    "atomic<", "mutex<",
                                ]
                                .iter()
                                .any(|t| after_colon.starts_with(t))
                                || matches!(
                                    after_colon,
                                    "i8" | "u8"
                                        | "i32"
                                        | "u32"
                                        | "i64"
                                        | "u64"
                                        | "usize"
                                        | "f32"
                                        | "f64"
                                        | "bool"
                                        | "str"
                                );
                            if is_type {
                                let ty = self.parse_type_annotation(after_colon, type_at);
                                (before_colon.to_string(), Some(ty))
                            } else {
                                match FormatSpec::parse(after_raw) {
                                    Ok(f) => spec = Some(f),
                                    Err(why) => self.errors.push(bad_format(
                                        after_colon,
                                        why,
                                        Span::new(type_at, type_at + after_colon.len() as u32),
                                    )),
                                }
                                (before_colon.to_string(), None)
                            }
                        }
                    };
                    parts.push(Part::Expr {
                        expr_str,
                        at,
                        braces,
                        ascribed,
                        ty_annotation,
                        spec,
                    });
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            parts.push(Part::Text(unescape(&cur)));
        }

        // Helper: build an AstExpr for a single part.
        let mut problems: Vec<ParseError> = Vec::new();
        let mut make_part = |p: &Part| -> AstExpr {
            match p {
                Part::Text(s) => AstExpr::StringLit {
                    value: s.clone(),
                    span,
                },
                Part::Expr {
                    expr_str,
                    at,
                    braces,
                    ascribed,
                    ty_annotation,
                    spec,
                } => {
                    let expr_span = Span::new(*at, *at + expr_str.len() as u32);
                    // Parse the expression string, its tokens placed where
                    // the expression is in the file.
                    let mut expr_tokens = crate::parser::lexer::Lexer::new(expr_str)
                        .tokenize()
                        .unwrap_or_default();
                    for tok in &mut expr_tokens {
                        tok.span = Span::new(tok.span.start.0 + *at, tok.span.end.0 + *at);
                    }
                    let mut expr_parser = Parser::new(&expr_tokens);
                    let mut expr = match expr_parser.parse_expr() {
                        Ok(e) => {
                            // `{a b}` showed `a` and dropped the rest.
                            if !matches!(expr_parser.peek_tok(), Token::Eof) {
                                problems.push(ParseError::UnexpectedToken {
                                    expected: "`}` after the expression".to_owned(),
                                    found: format!("{}", expr_parser.peek_tok()),
                                    span: expr_parser.current_span(),
                                });
                            }
                            e
                        }
                        // The name lookup reports it, unless the parser knows the mistake.
                        Err(e) => {
                            if matches!(e, ParseError::Diag { .. }) {
                                problems.push(e);
                            }
                            AstExpr::Ident(crate::parser::ast::Ident {
                                name: expr_str.clone(),
                                span: expr_span,
                            })
                        }
                    };
                    // Apply type annotation if present (via `to` cast)
                    if let Some(ty) = ty_annotation {
                        expr = AstExpr::Cast {
                            expr: Box::new(expr),
                            ty: ty.clone(),
                            span: *ascribed,
                        };
                    }
                    // Wrap with to_str for interpolation
                    match spec {
                        Some(f) => f.apply(expr, *braces),
                        None => call_builtin("to_str", vec![expr], *braces),
                    }
                }
            }
        };

        if parts.is_empty() {
            return AstExpr::StringLit {
                value: String::new(),
                span,
            };
        }

        // Build right-to-left concat chain.
        let mut expr = make_part(parts.last().expect("parts is non-empty, checked above"));
        for p in parts[..parts.len() - 1].iter().rev() {
            let left = make_part(p);
            expr = AstExpr::Call {
                callee: Ident {
                    name: "concat".into(),
                    span,
                },
                args: vec![left, expr],
                named_args: vec![],
                span,
            };
        }
        self.errors.append(&mut problems);
        expr
    }

    /// Parse a type annotation string (e.g., "i64", "list<f64>") into an AstType,
    /// placed at `at` in the file.
    fn parse_type_annotation(&self, type_str: &str, at: u32) -> AstType {
        let mut tokens = crate::parser::lexer::Lexer::new(type_str)
            .tokenize()
            .unwrap_or_default();
        for tok in &mut tokens {
            tok.span = Span::new(tok.span.start.0 + at, tok.span.end.0 + at);
        }
        let mut ty_parser = Parser::new(&tokens);
        ty_parser.parse_type().unwrap_or(AstType::Named(
            type_str.to_string(),
            Span::new(at, at + type_str.len() as u32),
        ))
    }
}

// ---------------------------------------------------------------------------
// f-string formats
// ---------------------------------------------------------------------------

/// `name(args)`, a call the parser writes.
fn call_builtin(name: &str, args: Vec<AstExpr>, span: Span) -> AstExpr {
    AstExpr::Call {
        callee: Ident {
            name: name.to_owned(),
            span,
        },
        args,
        named_args: vec![],
        span,
    }
}

/// The last `:` of `s` outside brackets and string literals.
fn top_level_colon(s: &str) -> Option<usize> {
    let (mut depth, mut quoted, mut escaped) = (0i32, false, false);
    let mut found = None;
    for (i, c) in s.char_indices() {
        if quoted {
            quoted = escaped || c != '"';
            escaped = !escaped && c == '\\';
            continue;
        }
        match c {
            '"' => quoted = true,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ':' if depth == 0 => found = Some(i),
            _ => {}
        }
    }
    found
}

/// What follows the colon in `{x:>8.2f}`: `[< ^ >][0][width][.digits][f]`.
#[derive(Clone, Debug, PartialEq)]
struct FormatSpec {
    align: Option<char>,
    zeros: bool,
    width: usize,
    digits: Option<usize>,
}

impl FormatSpec {
    fn parse(text: &str) -> Result<Self, &'static str> {
        let mut rest = text.trim();
        let take_number = |rest: &mut &str| {
            let n = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            let (digits, after) = rest.split_at(n);
            *rest = after;
            digits.parse::<usize>().ok()
        };
        let align = rest.chars().next().filter(|c| "<^>".contains(*c));
        if align.is_some() {
            rest = &rest[1..];
        }
        let zeros = rest.starts_with('0') && rest[1..].starts_with(|c: char| c.is_ascii_digit());
        let width = take_number(&mut rest).unwrap_or(0);
        let digits = match rest.strip_prefix('.') {
            None => None,
            Some(after) => {
                rest = after;
                Some(take_number(&mut rest).ok_or("the `.` needs a number of decimals after it")?)
            }
        };
        rest = match rest.strip_prefix('f') {
            Some(_) if digits.is_none() => {
                return Err("`f` needs the number of decimals, as in `.2f`")
            }
            Some(after) => after,
            // `{n:3d}`: a whole number.
            None if digits.is_none() => rest.strip_prefix('d').unwrap_or(rest),
            None => rest,
        };
        if !rest.is_empty() {
            return Err("only an alignment (`<`, `^`, `>`), a width and `.2f` are understood");
        }
        if align.is_none() && width == 0 && digits.is_none() {
            return Err("it says nothing");
        }
        Ok(FormatSpec {
            align,
            zeros,
            width,
            digits,
        })
    }

    /// `x` as text in this format.
    fn apply(&self, x: AstExpr, span: Span) -> AstExpr {
        let int = |n: usize| AstExpr::IntLit {
            value: n as i64,
            span: Span::at(span.start.0),
        };
        let text = match self.digits {
            Some(d) => call_builtin("iris_fmt_fixed", vec![x, int(d)], span),
            None => call_builtin("to_str", vec![x], span),
        };
        if self.width == 0 {
            return text;
        }
        let side = match self.align {
            Some('<') => 0,
            Some('^') => 1,
            _ if self.zeros => 3,
            Some(_) => 2,
            None if self.digits.is_some() => 2,
            // Decided by the value's type when the call is lowered.
            None => 4,
        };
        let at = Span::at(span.start.0);
        call_builtin("iris_fmt_pad", vec![text, int(self.width), int(side)], at)
    }
}

fn bad_format(text: &str, why: &str, span: Span) -> ParseError {
    ParseError::rich(
        "E0005",
        crate::diagnostics::Diagnostic::error(format!("`{text}` is not a format: {why}"))
            .with_primary_span(span.start.0, span.end.0, None)
            .with_help("formats look like `{x:.2f}`, `{n:>6}`, `{n:06}` or `{name:<12}`"),
    )
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::lexer::Lexer;

    /// Helper: parse source to AST module, expecting no errors.
    fn parse_ok(src: &str) -> AstModule {
        let tokens = Lexer::new(src).tokenize().expect("lex failed");
        let mut parser = Parser::new(&tokens);
        let (module, errors) = parser.parse_module_recovering();
        assert!(errors.is_empty(), "unexpected parse errors: {:?}", errors);
        module
    }

    /// Helper: parse source and expect at least one parse error.
    fn parse_err(src: &str) -> Vec<crate::error::ParseError> {
        let tokens = Lexer::new(src).tokenize().expect("lex failed");
        let mut parser = Parser::new(&tokens);
        let (_module, errors) = parser.parse_module_recovering();
        assert!(!errors.is_empty(), "expected parse errors but got none");
        errors
    }

    // -- Where a statement ends -------------------------------------------

    #[test]
    fn a_statement_ends_at_a_semicolon_a_line_break_or_the_end_of_its_block() {
        for body in [
            "val a = 6; val b = a; b",
            "val a = 6\n val b = a\n b",
            "var a = 6; a = 7; a += 1; a",
            "val (a, b) = (1, 2); val [c, ..rest] = [a, b]; c",
            "if true { return 1 } return 2",
            "for i in 0..3 { if i > 1 { break } continue } 0",
            "val a = 6 // the rest is a comment\n a",
            "val a = 6 /// so is this\n a",
            "val a = 6\n // one\n /// two\n a",
            "val a = 6\n    + 1\n a",
        ] {
            parse_ok(&format!("def f() -> i64 {{ {body} }}"));
        }
    }

    #[test]
    fn a_second_statement_on_a_line_needs_a_semicolon() {
        for body in [
            "val b = 6 & 3\n b",
            "val b = 6 3\n b",
            "val b = 6 println(b)\n b",
            "val (a, b) = (1, 2) 3\n b",
            "val [a, ..rest] = [1, 2] 3\n a",
            "var b = 6\n b = b & 3\n b",
            "var b = 6\n b += 1 & 3\n b",
            "return 6 & 3",
            "6 & 3",
            "defer println(1) println(2)\n 0",
        ] {
            parse_err(&format!("def f() -> i64 {{ {body} }}"));
        }
    }

    // -- Doc comments inside declarations ---------------------------------

    #[test]
    fn parse_doc_comments_on_fields_and_variants() {
        let m = parse_ok(
            "record R {\n    /// the x\n    x: i64 = 1,\n    /// the y\n    y: f64,\n    /// trailing\n}\n\
             choice C {\n    /// first\n    A,\n    /// with a payload\n    B(i64, str),\n    /// trailing\n}\n",
        );
        let fields: Vec<&str> = m.structs[0]
            .fields
            .iter()
            .map(|f| f.name.name.as_str())
            .collect();
        assert_eq!(fields, ["x", "y"]);
        let variants: Vec<&str> = m.enums[0]
            .variants
            .iter()
            .map(|v| v.name.name.as_str())
            .collect();
        assert_eq!(variants, ["A", "B"]);
        assert_eq!(m.enums[0].variants[1].fields.len(), 2);
    }

    // -- Structured block scopes -------------------------------------------

    #[test]
    fn parse_assigns_unique_scope_ids_to_nested_blocks() {
        let m = parse_ok(
            r#"
            def main() -> i64 {
                val x = { val a = 1; a }
                { val b = 2; b + x }
            }
            "#,
        );
        let body = &m.functions[0].body;
        assert!(body.scope_id > 0, "source blocks get a real scope id");
        let AstStmt::Let { init, .. } = &body.stmts[0] else {
            panic!("expected a let binding");
        };
        let AstExpr::Block(inner) = init.as_ref() else {
            panic!("expected a block initializer");
        };
        let AstExpr::Block(tail) = body.tail.as_deref().expect("tail block") else {
            panic!("expected a tail block");
        };
        let ids = [body.scope_id, inner.scope_id, tail.scope_id];
        assert_eq!(ids, [1, 2, 3], "scope ids are stable and source-ordered");
    }

    #[test]
    fn parse_empty_function() {
        let m = parse_ok("def main() -> i64 { 0 }");
        assert_eq!(m.functions.len(), 1);
        assert_eq!(m.functions[0].name.name, "main");
    }

    #[test]
    fn parse_function_with_params() {
        let m = parse_ok("def add(a: i64, b: i64) -> i64 { a + b }");
        assert_eq!(m.functions.len(), 1);
        assert_eq!(m.functions[0].params.len(), 2);
        assert_eq!(m.functions[0].params[0].name.name, "a");
        assert_eq!(m.functions[0].params[1].name.name, "b");
    }

    #[test]
    fn parse_multiple_functions() {
        let src = r#"
            def foo() -> i64 { 1 }
            def bar() -> i64 { 2 }
            def baz() -> i64 { 3 }
        "#;
        let m = parse_ok(src);
        assert_eq!(m.functions.len(), 3);
    }

    // -- Records and Enums ------------------------------------------------

    #[test]
    fn parse_record() {
        let m = parse_ok("record Point { x: f64, y: f64 }");
        assert_eq!(m.structs.len(), 1);
        assert_eq!(m.structs[0].name.name, "Point");
        assert_eq!(m.structs[0].fields.len(), 2);
    }

    #[test]
    fn parse_enum() {
        let m = parse_ok("choice Color { Red, Green, Blue }");
        assert_eq!(m.enums.len(), 1);
        assert_eq!(m.enums[0].name.name, "Color");
        assert_eq!(m.enums[0].variants.len(), 3);
    }

    // -- Control flow -----------------------------------------------------

    #[test]
    fn parse_if_else() {
        let m = parse_ok("def f(x: i64) -> i64 { if x > 0 { x } else { 0 - x } }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_while_loop() {
        let m = parse_ok("def f() -> i64 { var i = 0; while i < 10 { i = i + 1; } i }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_for_range() {
        let m = parse_ok("def f() -> i64 { for i in 0..10 { print(to_str(i)); } 0 }");
        assert_eq!(m.functions.len(), 1);
    }

    // -- Bindings ---------------------------------------------------------

    #[test]
    fn parse_val_binding() {
        let m = parse_ok("def f() -> i64 { val x = 42; x }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_var_binding() {
        let m = parse_ok("def f() -> i64 { var x = 0; x = 1; x }");
        assert_eq!(m.functions.len(), 1);
    }

    // -- Types ------------------------------------------------------------

    #[test]
    fn parse_tensor_type() {
        let m = parse_ok("def f(t: tensor<f32, [3, 4]>) -> i64 { 0 }");
        assert_eq!(m.functions[0].params.len(), 1);
    }

    #[test]
    fn parse_option_type() {
        let m = parse_ok("def f() -> option<i64> { none }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_result_type() {
        let m = parse_ok("def f() -> result<i64, str> { ok(42) }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_list_type() {
        let m = parse_ok("def f(l: list<i64>) -> i64 { 0 }");
        assert_eq!(m.functions.len(), 1);
    }

    #[test]
    fn parse_map_type() {
        let m = parse_ok("def f(m: map<str, i64>) -> i64 { 0 }");
        assert_eq!(m.functions.len(), 1);
    }

    // -- Closures ---------------------------------------------------------

    #[test]
    fn parse_closure() {
        let m = parse_ok("def f() -> i64 { val double = |x: i64| x * 2; double(21) }");
        assert_eq!(m.functions.len(), 1);
    }

    // -- Pattern matching -------------------------------------------------

    #[test]
    fn parse_when_expression() {
        let src = r#"
            choice Dir { Up, Down }
            def f(d: Dir) -> i64 {
                when d {
                    Dir.Up   => 1,
                    Dir.Down => 0,
                }
            }
        "#;
        let m = parse_ok(src);
        assert_eq!(m.enums.len(), 1);
        assert_eq!(m.functions.len(), 1);
    }

    // -- Const declarations -----------------------------------------------

    #[test]
    fn parse_const() {
        let m = parse_ok("const PI: f64 = 3.14159");
        assert_eq!(m.consts.len(), 1);
    }

    // -- Error recovery ---------------------------------------------------

    #[test]
    fn parse_missing_return_type() {
        // Since 2026-10-20 a function without `-> T` returns `unit`.
        let m = parse_ok("def f() { println(\"x\"); }");
        assert!(matches!(&m.functions[0].return_ty, AstType::Named(n, _) if n == "unit"));
    }

    #[test]
    fn parse_missing_closing_brace() {
        let _ = parse_err("def f() -> i64 { 0");
    }

    #[test]
    fn empty_token_slice_is_treated_as_eof() {
        let mut parser = Parser::new(&[]);
        let (module, errors) = parser.parse_module_recovering();
        assert!(errors.is_empty());
        assert!(module.functions.is_empty());
    }

    #[test]
    fn parse_inline_module_error_recovery_always_makes_progress() {
        let src = r#"
            mod arithmetic {
                pub def triple(value: i64) -> i64 { return value * 3 };
            };
            bring arithmetic
            def main() -> i64 { return triple(14) }
        "#;
        let tokens = Lexer::new(src).tokenize().expect("lex failed");
        let mut parser = Parser::new(&tokens);
        let (module, errors) = parser.parse_module_recovering();
        assert_eq!(errors.len(), 2, "unexpected recovery errors: {errors:?}");
        assert!(module
            .functions
            .iter()
            .any(|function| function.name.name == "main"));
    }

    // -- Bring (imports) --------------------------------------------------

    #[test]
    fn parse_bring() {
        let m = parse_ok("bring std.math\ndef f() -> i64 { 0 }");
        assert_eq!(m.brings.len(), 1);
    }

    // -- Traits and impls -------------------------------------------------

    #[test]
    fn parse_trait() {
        let m = parse_ok("trait Printable { def to_string(self: Self) -> str }");
        assert_eq!(m.traits.len(), 1);
    }

    // -- Complex programs -------------------------------------------------

    #[test]
    fn parse_full_program() {
        let src = r#"
            record Point { x: f64, y: f64 }
            choice Shape { Circle, Square }
            const MAX: i64 = 100
            def distance(a: Point, b: Point) -> f64 {
                val dx = b.x - a.x;
                val dy = b.y - a.y;
                sqrt(dx * dx + dy * dy)
            }
            def main() -> i64 {
                val p1 = Point { x: 0.0, y: 0.0 };
                val p2 = Point { x: 3.0, y: 4.0 };
                val d = distance(p1, p2);
                0
            }
        "#;
        let m = parse_ok(src);
        assert_eq!(m.structs.len(), 1);
        assert_eq!(m.enums.len(), 1);
        assert_eq!(m.consts.len(), 1);
        assert_eq!(m.functions.len(), 2);
    }

    #[test]
    fn test_recursion_limit_exceeded() {
        // Deeply nested parentheses (expressions)
        let deep_expr = "(".repeat(35) + "1" + &")".repeat(35);
        let src_expr = format!("def main() -> i64 {{ {deep_expr} }}");
        let tokens = crate::parser::lexer::Lexer::new(&src_expr)
            .tokenize()
            .unwrap();
        let mut parser = Parser::new(&tokens);
        let (_module, errors) = parser.parse_module_recovering();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ParseError::RecursionLimitExceeded { ref context, .. } if context == "expression")),
            "expected RecursionLimitExceeded for expression, got: {:?}",
            errors
        );

        // Deeply nested blocks
        let deep_blocks = "{ ".repeat(20) + "1" + &" }".repeat(20);
        let src_block = format!("def main() -> i64 {deep_blocks}");
        let tokens = crate::parser::lexer::Lexer::new(&src_block)
            .tokenize()
            .unwrap();
        let mut parser = Parser::new(&tokens);
        let (_module, errors) = parser.parse_module_recovering();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ParseError::RecursionLimitExceeded { ref context, .. } if context == "block")),
            "expected RecursionLimitExceeded for block, got: {:?}",
            errors
        );

        // Deeply nested types
        let deep_type = "option<".repeat(35) + "i64" + &">".repeat(35);
        let src_type = format!("def main(x: {deep_type}) -> i64 {{ 0 }}");
        let tokens = crate::parser::lexer::Lexer::new(&src_type)
            .tokenize()
            .unwrap();
        let mut parser = Parser::new(&tokens);
        let (_module, errors) = parser.parse_module_recovering();
        assert!(
            errors
                .iter()
                .any(|e| matches!(e, ParseError::RecursionLimitExceeded { ref context, .. } if context == "type")),
            "expected RecursionLimitExceeded for type, got: {:?}",
            errors
        );
    }

    #[test]
    fn test_parse_ctfe_array_len_and_slice() {
        let m1 = parse_ok("record Buffer { data: [i64; 2 + 3 * 4] }");
        let field_ty = &m1.structs[0].fields[0].ty;
        match field_ty {
            AstType::Array { len, .. } => assert_eq!(*len, 14),
            _ => panic!("expected AstType::Array, got {:?}", field_ty),
        }

        let m2 = parse_ok("def process(s: &[f64]) -> i64 { return 0 }");
        let param_ty = &m2.functions[0].params[0].ty;
        match param_ty {
            AstType::Ref(inner, _) => match **inner {
                AstType::Slice(ref elem, _) => match **elem {
                    AstType::Scalar(AstScalarKind::F64, _) => {}
                    ref other => panic!("expected f64 elem, got {:?}", other),
                },
                ref other => panic!("expected AstType::Slice, got {:?}", other),
            },
            ref other => panic!("expected AstType::Ref, got {:?}", other),
        }

        let m3 = parse_ok("def mutate(s: &mut [i32]) -> i64 { return 0 }");
        let param_ty = &m3.functions[0].params[0].ty;
        match param_ty {
            AstType::RefMut(inner, _) => match **inner {
                AstType::Slice(ref elem, _) => match **elem {
                    AstType::Scalar(AstScalarKind::I32, _) => {}
                    ref other => panic!("expected i32 elem, got {:?}", other),
                },
                ref other => panic!("expected AstType::Slice, got {:?}", other),
            },
            ref other => panic!("expected AstType::RefMut, got {:?}", other),
        }
    }

    #[test]
    fn line_start_paren_after_field_access_is_a_new_expression() {
        // `x = r.action` then a line `(7, 2)`: an assignment, then the block's
        // tuple. It used to parse as the method call `r.action(7, 2)`.
        let m = parse_ok(
            "def f(r: Step) -> (i64, i64) {\n    var x = 0\n    x = r.action\n    (7, 2)\n}",
        );
        let body = &m.functions[0].body;
        assert_eq!(body.stmts.len(), 2);
        assert!(matches!(
            &body.stmts[1],
            AstStmt::Assign { value, .. } if matches!(value.as_ref(), AstExpr::FieldAccess { .. })
        ));
        assert!(matches!(body.tail.as_deref(), Some(AstExpr::Tuple { .. })));
        // On the same line it is still a method call, and a `.` that starts
        // a line still continues the expression before it.
        let m2 = parse_ok("def g(r: Step) -> i64 {\n    val y = r\n        .scaled(2)\n    y\n}");
        assert!(matches!(
            &m2.functions[0].body.stmts[0],
            AstStmt::Let { init, .. } if matches!(init.as_ref(), AstExpr::MethodCall { .. })
        ));
    }

    #[test]
    fn line_start_deref_assign_and_negation_after_brace_do_not_merge_across_newline() {
        let m1 = parse_ok(
            "def main() -> i64 {\n    val x: i64 = 41\n    val c = 1 + 1\n    val y = if c == 2 { &mut x } else { &mut x }\n    *y = 7\n    0\n}",
        );
        let stmts1 = &m1.functions[0].body.stmts;
        assert_eq!(stmts1.len(), 4);
        assert!(matches!(
            &stmts1[3],
            AstStmt::Assign { target, .. } if matches!(target.as_ref(), AstExpr::Deref { .. })
        ));

        let m2 = parse_ok(
            "def main() -> i64 {\n    val x: i64 = 41\n    val y = &mut x\n    *y = 7\n    0\n}",
        );
        let stmts2 = &m2.functions[0].body.stmts;
        assert_eq!(stmts2.len(), 3);
        assert!(matches!(
            &stmts2[2],
            AstStmt::Assign { target, .. } if matches!(target.as_ref(), AstExpr::Deref { .. })
        ));

        let m3 =
            parse_ok("def f(c: bool) -> i64 {\n    val a = if c { 10 } else { 20 }\n    -1\n}");
        assert_eq!(m3.functions[0].body.stmts.len(), 1);
        assert!(matches!(
            m3.functions[0].body.tail.as_deref(),
            Some(AstExpr::UnaryOp {
                op: AstUnaryOp::Neg,
                ..
            })
        ));

        // Explicit grouping parens and unambiguous multiline multiplication keep multiplying,
        // while a block inside parens resets statement scope internally and restores outer group depth.
        let m4 = parse_ok(
            "def mul(c: bool, alpha: i64, beta: i64) -> i64 {\n    val p = (\n        if c { 1 } else { 2 }\n        * 3\n    )\n    val q = alpha\n        * beta\n    val r = (\n        {\n            if c { 1 } else { 2 }\n            -1\n        }\n        * 3\n    )\n    p + q + r\n}",
        );
        for stmt in &m4.functions[0].body.stmts {
            match stmt {
                AstStmt::Let { init, .. } => assert!(matches!(
                    init.as_ref(),
                    AstExpr::BinOp {
                        op: AstBinOp::Mul,
                        ..
                    }
                )),
                other => panic!("expected AstStmt::Let, got {:?}", other),
            }
        }
    }
}
