use crate::diagnostics::Diagnostic;
use crate::error::ParseError;

/// A byte offset within the source string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BytePos(pub u32);

/// A half-open `[start, end)` byte range in the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: BytePos,
    pub end: BytePos,
}

impl Span {
    pub fn new(start: u32, end: u32) -> Self {
        Self {
            start: BytePos(start),
            end: BytePos(end),
        }
    }

    /// Creates a zero-length span at position `pos` (for synthetic nodes).
    pub fn at(pos: u32) -> Self {
        Self::new(pos, pos)
    }

    pub fn merge(self, other: Span) -> Span {
        Span {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Keywords
    Def,
    Val,
    Var,
    Let,
    Return,
    If,
    Else,
    While,
    Loop,
    Break,
    Continue,
    // Record (struct) keyword
    Record,
    // Reserved for future use
    Bring,
    When,
    /// `match` keyword — alias for `when`
    Match,
    Choice,
    /// `for` keyword in range loops
    For,
    /// `in` keyword in range loops
    In,
    /// `spawn` keyword for concurrent task creation
    Spawn,
    /// `par` keyword for parallel for-loop
    Par,
    /// `async` keyword for async function definitions
    Async,
    /// `await` keyword for awaiting async expressions
    Await,
    /// `const` keyword for global constant declarations
    Const,
    /// `type` keyword for type alias declarations
    Type,
    /// `trait` keyword for trait definitions
    Trait,
    /// `impl` keyword for trait implementations
    Impl,
    /// `pub` visibility modifier
    Pub,
    /// `extern` keyword for FFI declarations
    Extern,
    /// `mod` keyword for inline module blocks
    Mod,
    // Model DSL keywords
    Model,
    Layer,
    Input,
    Output,

    /// `effect` keyword for effect annotations on function signatures
    Effect,

    /// `with` keyword for effect mask blocks (`with pure { ... }`)
    With,

    /// `dyn` keyword for trait objects (`dyn Trait`)
    Dyn,

    /// `resume` keyword inside handler arms (`k(p) -> resume(v) => body`)
    Resume,

    /// `defer` keyword — evaluate expression on scope exit (LIFO order)
    Defer,

    /// `try` keyword for try/catch error handling
    Try,

    /// `catch` keyword for try/catch error handling
    Catch,

    /// `raise` keyword for explicitly raising algebraic effects
    Raise,

    /// `move` keyword — explicit ownership transfer (affine type)
    Move,

    /// `unsafe` keyword — marks a block as unsafe (currently a regular block)
    Unsafe,

    /// `defmacro` keyword for macro definitions
    DefMacro,

    /// `select` keyword for channel multiplexing (`select! { ... }`)
    Select,

    /// `yield` keyword for generator functions — produces values into an accumulator list
    Yield,

    // Type keywords
    F32,
    F64,
    I32,
    I64,
    I8,
    U8,
    U32,
    U64,
    Usize,
    Bool,
    Tensor,
    /// `str` type keyword
    Str,

    // Literals
    IntLit(i64),
    /// `9223372036854775808`, one more than an `i64` holds: only its negation
    /// is a number.
    TwoTo63,
    /// A decimal number that only fits a `u64`.
    BigInt(u64),
    FloatLit(f64),
    BoolLit(bool),
    StringLit(String),
    /// Single-quoted character literal `'A'` or escape `'\n'`, stored as its byte value.
    CharLit(i64),
    Ident(String),

    // Punctuation
    LParen,      // (
    RParen,      // )
    LBrace,      // {
    RBrace,      // }
    LBracket,    // [
    RBracket,    // ]
    LAngle,      // <
    RAngle,      // >
    Comma,       // ,
    Colon,       // :
    DoubleColon, // ::
    Semi,        // ;
    Arrow,       // ->
    Eq,          // =
    EqEq,        // ==
    NotEq,       // !=
    LtEq,        // <=
    GtEq,        // >=
    LtGt,        // <>

    // Compound assignment operators
    PlusEq,    // +=
    MinusEq,   // -=
    StarEq,    // *=
    SlashEq,   // /=
    PercentEq, // %=

    // Arithmetic operators
    Plus,
    Minus,
    Star,
    Slash,
    Percent, // %

    /// `!` (logical NOT prefix)
    Bang,

    /// `to` cast operator
    To,

    /// `.` field access
    Dot,

    /// `..` range separator used in `for i in start..end`
    DotDot,

    /// `..=` inclusive range used in range patterns
    DotDotEq,

    /// `by` keyword for step in range loops: `0..10 by 2`
    By,

    /// `=>` fat arrow used in `when` arms
    FatArrow,

    /// `&&` logical AND
    AmpAmp,
    /// Single `&` for borrow / reference types
    Amp,
    /// `||` logical OR
    PipePipe,
    /// `|` single pipe (for lambda parameter delimiters)
    Pipe,

    /// `?` try / error-propagation operator
    Question,

    /// `??` null coalescing operator
    QuestionQuestion,

    /// `@` attribute sigil (e.g. `@differentiable`)
    At,

    /// `f"..."` string with `{ident}` interpolation placeholders.
    /// The payload is the raw content (with `{...}` markers preserved).
    FStringLit(String),

    /// `/// doc comment text`
    DocComment(String),

    Eof,
}

impl std::fmt::Display for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Token::Def => write!(f, "def"),
            Token::Val => write!(f, "val"),
            Token::Var => write!(f, "var"),
            Token::Let => write!(f, "let"),
            Token::Return => write!(f, "return"),
            Token::If => write!(f, "if"),
            Token::Else => write!(f, "else"),
            Token::While => write!(f, "while"),
            Token::Loop => write!(f, "loop"),
            Token::Break => write!(f, "break"),
            Token::Continue => write!(f, "continue"),
            Token::Record => write!(f, "record"),
            Token::Trait => write!(f, "trait"),
            Token::Impl => write!(f, "impl"),
            Token::Pub => write!(f, "pub"),
            Token::Extern => write!(f, "extern"),
            Token::Mod => write!(f, "mod"),
            Token::Bring => write!(f, "bring"),
            Token::When => write!(f, "when"),
            Token::Match => write!(f, "match"),
            Token::Choice => write!(f, "choice"),
            Token::For => write!(f, "for"),
            Token::In => write!(f, "in"),
            Token::Spawn => write!(f, "spawn"),
            Token::Par => write!(f, "par"),
            Token::Async => write!(f, "async"),
            Token::Await => write!(f, "await"),
            Token::Const => write!(f, "const"),
            Token::Type => write!(f, "type"),
            Token::Model => write!(f, "model"),
            Token::Layer => write!(f, "layer"),
            Token::Input => write!(f, "input"),
            Token::Output => write!(f, "output"),
            Token::Effect => write!(f, "effect"),
            Token::With => write!(f, "with"),

            Token::Dyn => write!(f, "dyn"),
            Token::Resume => write!(f, "resume"),
            Token::Defer => write!(f, "defer"),
            Token::Try => write!(f, "try"),
            Token::Catch => write!(f, "catch"),
            Token::Raise => write!(f, "raise"),
            Token::Move => write!(f, "move"),
            Token::Unsafe => write!(f, "unsafe"),
            Token::DefMacro => write!(f, "defmacro"),
            Token::Select => write!(f, "select"),
            Token::Yield => write!(f, "yield"),
            Token::F32 => write!(f, "f32"),
            Token::F64 => write!(f, "f64"),
            Token::I32 => write!(f, "i32"),
            Token::I64 => write!(f, "i64"),
            Token::I8 => write!(f, "i8"),
            Token::U8 => write!(f, "u8"),
            Token::U32 => write!(f, "u32"),
            Token::U64 => write!(f, "u64"),
            Token::Usize => write!(f, "usize"),
            Token::Bool => write!(f, "bool"),
            Token::Tensor => write!(f, "tensor"),
            Token::Str => write!(f, "str"),
            Token::IntLit(n) => write!(f, "{}", n),
            Token::TwoTo63 => write!(f, "9223372036854775808"),
            Token::BigInt(n) => write!(f, "{n}"),
            Token::FloatLit(n) => write!(f, "{}", n),
            Token::BoolLit(b) => write!(f, "{}", b),
            Token::StringLit(s) => write!(f, "\"{}\"", s),
            Token::CharLit(c) => write!(f, "'{}'", *c as u8 as char),
            Token::Ident(s) => write!(f, "{}", s),
            Token::LParen => write!(f, "("),
            Token::RParen => write!(f, ")"),
            Token::LBrace => write!(f, "{{"),
            Token::RBrace => write!(f, "}}"),
            Token::LBracket => write!(f, "["),
            Token::RBracket => write!(f, "]"),
            Token::LAngle => write!(f, "<"),
            Token::RAngle => write!(f, ">"),
            Token::Comma => write!(f, ","),
            Token::Colon => write!(f, ":"),
            Token::DoubleColon => write!(f, "::"),
            Token::Semi => write!(f, ";"),
            Token::Arrow => write!(f, "->"),
            Token::Eq => write!(f, "="),
            Token::EqEq => write!(f, "=="),
            Token::NotEq => write!(f, "!="),
            Token::LtEq => write!(f, "<="),
            Token::GtEq => write!(f, ">="),
            Token::LtGt => write!(f, "<>"),
            Token::PlusEq => write!(f, "+="),
            Token::MinusEq => write!(f, "-="),
            Token::StarEq => write!(f, "*="),
            Token::SlashEq => write!(f, "/="),
            Token::PercentEq => write!(f, "%="),
            Token::Plus => write!(f, "+"),
            Token::Minus => write!(f, "-"),
            Token::Star => write!(f, "*"),
            Token::Slash => write!(f, "/"),
            Token::Percent => write!(f, "%"),
            Token::Bang => write!(f, "!"),
            Token::To => write!(f, "to"),
            Token::Dot => write!(f, "."),
            Token::DotDot => write!(f, ".."),
            Token::DotDotEq => write!(f, "..="),
            Token::By => write!(f, "by"),
            Token::FatArrow => write!(f, "=>"),
            Token::AmpAmp => write!(f, "&&"),
            Token::Amp => write!(f, "&"),
            Token::PipePipe => write!(f, "||"),
            Token::Pipe => write!(f, "|"),
            Token::Question => write!(f, "?"),
            Token::QuestionQuestion => write!(f, "??"),
            Token::At => write!(f, "@"),
            Token::FStringLit(s) => write!(f, "f\"{}\"", s),
            Token::DocComment(s) => write!(f, "///{}", s),
            Token::Eof => write!(f, "<eof>"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Spanned<T> {
    pub node: T,
    pub span: Span,
    /// A line break separates this token from the one before it. The parser
    /// ends a statement there, and does not continue a call or index onto a
    /// new line.
    pub newline_before: bool,
}

/// What some editors write at the start of a UTF-8 file.
pub(crate) const BYTE_ORDER_MARK: char = '\u{feff}';

pub struct Lexer<'src> {
    src: &'src str,
    pos: usize,
}

impl<'src> Lexer<'src> {
    pub fn new(src: &'src str) -> Self {
        // Editors on Windows may start a file with a byte order mark. It is
        // skipped rather than cut off, so that spans still fit the file.
        let pos = src.len() - src.trim_start_matches(BYTE_ORDER_MARK).len();
        Self { src, pos }
    }

    /// Tokenizes the full source and returns a flat `Vec` of spanned tokens.
    /// Returns an error on any unrecognized character.
    pub fn tokenize(&mut self) -> Result<Vec<Spanned<Token>>, ParseError> {
        let mut tokens = Vec::new();
        loop {
            let doc = self.skip_whitespace_and_comments();
            if let Some(text) = doc {
                let span = Span::new(
                    (self.pos as u32).saturating_sub(text.len() as u32 + 3),
                    self.pos as u32,
                );
                tokens.push(Spanned {
                    newline_before: false,
                    node: Token::DocComment(text),
                    span,
                });
                continue;
            }
            if self.pos >= self.src.len() {
                let end = self.pos as u32;
                tokens.push(Spanned {
                    newline_before: false,
                    node: Token::Eof,
                    span: Span::at(end),
                });
                break;
            }
            let mut tok = self.next_token()?;
            let previous_end = tokens
                .iter()
                .rev()
                .find(|t: &&Spanned<Token>| !matches!(t.node, Token::DocComment(_)))
                .map(|t| t.span.end.0 as usize)
                .unwrap_or(0);
            tok.newline_before = self
                .src
                .get(previous_end..tok.span.start.0 as usize)
                .is_some_and(|gap| gap.contains('\n'));
            tokens.push(tok);
        }
        Ok(tokens)
    }

    fn skip_whitespace_and_comments(&mut self) -> Option<String> {
        loop {
            while self.pos < self.src.len() && self.src.as_bytes()[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.src[self.pos..].starts_with("///") {
                // Doc comment: capture the text and return it as a token.
                self.pos += 3; // skip the three slashes
                               // Capture text until end of line, stripping leading whitespace.
                let mut text = String::new();
                let mut first_non_ws = true;
                while self.pos < self.src.len() && self.src.as_bytes()[self.pos] != b'\n' {
                    let ch = self.src[self.pos..].chars().next()?;
                    if first_non_ws && ch.is_ascii_whitespace() {
                        self.pos += ch.len_utf8();
                        continue;
                    }
                    first_non_ws = false;
                    text.push(ch);
                    self.pos += ch.len_utf8();
                }
                // Trim trailing whitespace.
                text = text.trim_end().to_string();
                // Skip the newline if present.
                if self.pos < self.src.len() && self.src.as_bytes()[self.pos] == b'\n' {
                    self.pos += 1;
                }
                return Some(text);
            } else if self.src[self.pos..].starts_with("//") {
                // Line comment: skip to end of line.
                while self.pos < self.src.len() && self.src.as_bytes()[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else if self.src[self.pos..].starts_with("/*") {
                // Block comment: skip until matching `*/`.  Supports nesting.
                self.pos += 2;
                let mut depth = 1usize;
                while self.pos < self.src.len() && depth > 0 {
                    if self.src[self.pos..].starts_with("/*") {
                        depth += 1;
                        self.pos += 2;
                    } else if self.src[self.pos..].starts_with("*/") {
                        depth -= 1;
                        self.pos += 2;
                    } else {
                        self.advance_char();
                    }
                }
            } else {
                return None;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    /// Whether an exponent starts here: `e`/`E`, an optional sign, a digit.
    fn exponent_follows(&self) -> bool {
        let bytes = self.src.as_bytes();
        let at = |i: usize| bytes.get(self.pos + i).copied();
        if !matches!(at(0), Some(b'e' | b'E')) {
            return false;
        }
        match at(1) {
            Some(b'+' | b'-') => at(2).is_some_and(|b| b.is_ascii_digit()),
            Some(b) => b.is_ascii_digit(),
            None => false,
        }
    }

    fn peek2(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos + 1).copied()
    }

    fn current_char(&self) -> Option<char> {
        self.src.get(self.pos..)?.chars().next()
    }

    fn advance(&mut self) -> u8 {
        let b = self.src.as_bytes()[self.pos];
        self.pos += 1;
        b
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.current_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn next_token(&mut self) -> Result<Spanned<Token>, ParseError> {
        let start = self.pos as u32;
        let Some(ch) = self.peek() else {
            return Err(ParseError::UnexpectedEof {
                context: "lexer: unexpected end of input".into(),
            });
        };

        // Two-character tokens
        if ch == b'-' && self.peek2() == Some(b'>') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::Arrow,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'=' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::EqEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'=' && self.peek2() == Some(b'>') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::FatArrow,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'!' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::NotEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'<' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::LtEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'>' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::GtEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'<' && self.peek2() == Some(b'>') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::LtGt,
                span: Span::new(start, self.pos as u32),
            });
        }

        // `&&` logical AND
        if ch == b'&' && self.peek2() == Some(b'&') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::AmpAmp,
                span: Span::new(start, self.pos as u32),
            });
        }
        // Single `&` — borrow/reference
        if ch == b'&' {
            self.pos += 1;
            return Ok(Spanned {
                newline_before: false,
                node: Token::Amp,
                span: Span::new(start, self.pos as u32),
            });
        }
        // `||` logical OR
        if ch == b'|' && self.peek2() == Some(b'|') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::PipePipe,
                span: Span::new(start, self.pos as u32),
            });
        }

        // Compound assignment operators: +=, -=, *=, /=, %=
        if ch == b'+' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::PlusEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'-' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::MinusEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'*' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::StarEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'/' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::SlashEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        if ch == b'%' && self.peek2() == Some(b'=') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::PercentEq,
                span: Span::new(start, self.pos as u32),
            });
        }

        // `..=` inclusive range — must come before `..`
        if ch == b'.'
            && self.peek2() == Some(b'.')
            && self.src.as_bytes().get(self.pos + 2) == Some(&b'=')
        {
            self.pos += 3;
            return Ok(Spanned {
                newline_before: false,
                node: Token::DotDotEq,
                span: Span::new(start, self.pos as u32),
            });
        }
        // `..` range separator — must come before single `.`
        if ch == b'.' && self.peek2() == Some(b'.') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::DotDot,
                span: Span::new(start, self.pos as u32),
            });
        }

        // `::` path separator — must come before single `:`
        if ch == b':' && self.peek2() == Some(b':') {
            self.pos += 2;
            return Ok(Spanned {
                newline_before: false,
                node: Token::DoubleColon,
                span: Span::new(start, self.pos as u32),
            });
        }

        // Single-character punctuation
        let maybe_punct = match ch {
            b'(' => Some(Token::LParen),
            b')' => Some(Token::RParen),
            b'{' => Some(Token::LBrace),
            b'}' => Some(Token::RBrace),
            b'[' => Some(Token::LBracket),
            b']' => Some(Token::RBracket),
            b'<' => Some(Token::LAngle),
            b'>' => Some(Token::RAngle),
            b',' => Some(Token::Comma),
            b':' => Some(Token::Colon),
            b';' => Some(Token::Semi),
            b'=' => Some(Token::Eq),
            b'+' => Some(Token::Plus),
            b'-' => Some(Token::Minus),
            b'*' => Some(Token::Star),
            b'/' => Some(Token::Slash),
            b'%' => Some(Token::Percent),
            b'!' => Some(Token::Bang),
            b'.' => Some(Token::Dot),
            b'|' => Some(Token::Pipe),
            b'?' => {
                if self.pos + 1 < self.src.len() && self.src.as_bytes()[self.pos + 1] == b'?' {
                    self.pos += 1;
                    Some(Token::QuestionQuestion)
                } else {
                    Some(Token::Question)
                }
            }
            b'@' => Some(Token::At),
            _ => None,
        };
        if let Some(tok) = maybe_punct {
            self.pos += 1;
            return Ok(Spanned {
                newline_before: false,
                node: tok,
                span: Span::new(start, self.pos as u32),
            });
        }

        if ch == b'"' {
            return self.lex_string(start);
        }

        if ch == b'\'' {
            return self.lex_char(start);
        }

        if ch.is_ascii_digit() {
            return self.lex_number(start);
        }

        if ch.is_ascii_alphabetic() || ch == b'_' {
            // Detect r"..." raw string prefix before normal identifier
            if ch == b'r' && self.peek2() == Some(b'"') {
                self.pos += 1; // consume 'r'
                return self.lex_raw_string(start);
            }
            // Detect f"..." string interpolation prefix before normal identifier
            if ch == b'f' && self.peek2() == Some(b'"') {
                self.pos += 1; // consume 'f'
                return self.lex_fstring(start);
            }
            return Ok(self.lex_ident_or_keyword(start));
        }

        // `#include <stdio.h>` from C.
        if self.src[self.pos..].starts_with("#include") {
            return Err(ParseError::rich(
                "E0001",
                crate::diagnostics::Diagnostic::error("IRIS brings in modules with `bring`, not `#include`")
                    .with_primary_span(start, start + 8, None)
                    .with_help("`bring std.math` brings a standard module, `bring \"shapes.iris\"` a file beside this one"),
            ));
        }
        // `# comment` from Python or shell: offer the IRIS comment.
        if ch == b'#' {
            return Err(ParseError::rich(
                "E0001",
                crate::diagnostics::Diagnostic::error("comments in IRIS start with `//`, not `#`")
                    .with_primary_span(start, start + 1, None)
                    .with_fix(crate::diagnostics::Fix::replace(
                        "use `//`",
                        start,
                        start + 1,
                        "//",
                    )),
            ));
        }
        if matches!(ch, b'^' | b'~') {
            let message = if ch == b'^' {
                "write bitwise XOR with `bxor(1, 2)`"
            } else {
                "invert the bits with `bitnot(5)`"
            };
            return Err(ParseError::rich(
                "E0001",
                Diagnostic::error(message).with_primary_span(start, start + 1, None),
            ));
        }
        Err(ParseError::UnexpectedChar {
            ch: self.current_char().unwrap_or(ch as char),
            pos: start,
        })
    }

    fn lex_string(&mut self, start: u32) -> Result<Spanned<Token>, ParseError> {
        self.advance(); // consume opening `"`
        let mut s = String::new();
        loop {
            match self.peek() {
                None => return Err(ParseError::UnterminatedString { pos: start }),
                Some(b'"') => {
                    self.advance();
                    break;
                }
                Some(b'\\') => {
                    self.advance();
                    match self.peek() {
                        Some(b'n') => {
                            self.advance();
                            s.push('\n');
                        }
                        Some(b't') => {
                            self.advance();
                            s.push('\t');
                        }
                        Some(b'r') => {
                            self.advance();
                            s.push('\r');
                        }
                        Some(b'"') => {
                            self.advance();
                            s.push('"');
                        }
                        Some(b'\\') => {
                            self.advance();
                            s.push('\\');
                        }
                        Some(b'u') => s.push(self.unicode_escape(false)?),
                        other => {
                            return Err(ParseError::InvalidEscape {
                                ch: other.map(|b| b as char),
                                pos: self.pos as u32,
                            });
                        }
                    }
                }
                Some(_) => {
                    if let Some(ch) = self.advance_char() {
                        s.push(ch);
                    }
                }
            }
        }
        Ok(Spanned {
            newline_before: false,
            node: Token::StringLit(s),
            span: Span::new(start, self.pos as u32),
        })
    }

    /// Lex a raw string literal `r"..."`. Contents are taken literally (no escape processing).
    fn lex_raw_string(&mut self, start: u32) -> Result<Spanned<Token>, ParseError> {
        self.advance(); // consume `"` after `r`
        let mut s = String::new();
        loop {
            match self.peek() {
                None => return Err(ParseError::UnterminatedString { pos: start }),
                Some(b'"') => {
                    self.advance();
                    break;
                }
                Some(_) => {
                    if let Some(ch) = self.advance_char() {
                        s.push(ch);
                    }
                }
            }
        }
        Ok(Spanned {
            newline_before: false,
            node: Token::StringLit(s),
            span: Span::new(start, self.pos as u32),
        })
    }

    fn lex_char(&mut self, start: u32) -> Result<Spanned<Token>, ParseError> {
        self.advance(); // consume opening `'`
        let ch = match self.peek() {
            None => return Err(ParseError::UnterminatedString { pos: start }),
            Some(b'\\') => {
                self.advance();
                match self.peek() {
                    Some(b'n') => {
                        self.advance();
                        b'\n' as i64
                    }
                    Some(b't') => {
                        self.advance();
                        b'\t' as i64
                    }
                    Some(b'r') => {
                        self.advance();
                        b'\r' as i64
                    }
                    Some(b'\\') => {
                        self.advance();
                        b'\\' as i64
                    }
                    Some(b'\'') => {
                        self.advance();
                        b'\'' as i64
                    }
                    Some(b'0') => {
                        self.advance();
                        0i64
                    }
                    Some(b'u') => self.unicode_escape(true)? as i64,
                    other => {
                        return Err(ParseError::InvalidEscape {
                            ch: other.map(|b| b as char),
                            pos: self.pos as u32,
                        });
                    }
                }
            }
            Some(_c) => self.advance_char().unwrap_or(' ') as i64,
        };
        if self.peek() != Some(b'\'') {
            if let Some(e) = crate::parser::hints::single_quoted_string(self.src, start) {
                return Err(e);
            }
            return Err(ParseError::UnexpectedToken {
                expected: "a closing `'`".to_owned(),
                found: self
                    .peek()
                    .map(|b| (b as char).to_string())
                    .unwrap_or_else(|| "<eof>".into()),
                span: Span::new(start, self.pos as u32),
            });
        }
        self.advance(); // consume closing `'`
        Ok(Spanned {
            newline_before: false,
            node: Token::CharLit(ch),
            span: Span::new(start, self.pos as u32),
        })
    }

    /// Lex an f-string literal `f"..."` — the `f` has already been consumed.
    /// The raw content (including `{...}` markers) is stored verbatim, its
    /// escapes as written: the parser unescapes each part, and finds where an
    /// interpolated expression sits in the file by its offset in the raw
    /// text. Unescaped here, an expression's position could not be recovered,
    /// and an error inside one pointed at line 1.
    fn lex_fstring(&mut self, start: u32) -> Result<Spanned<Token>, ParseError> {
        self.advance(); // consume opening `"`
        let mut raw = String::new();
        // Where the braces begin that are still open, and whether a text with
        // `\"` around it has begun inside them, whose braces are only letters.
        let mut open: Vec<u32> = Vec::new();
        let mut inner_text = false;
        loop {
            match self.peek() {
                None => return Err(ParseError::UnterminatedString { pos: start }),
                Some(b'"') => {
                    if let Some(&brace) = open.first() {
                        return Err(open_brace(brace, self.pos as u32));
                    }
                    self.advance();
                    break;
                }
                Some(b'\\') => {
                    self.advance();
                    if self.peek() == Some(b'"') && !open.is_empty() {
                        inner_text = !inner_text;
                    }
                    match self.peek() {
                        Some(c @ (b'n' | b't' | b'r' | b'"' | b'\\')) => {
                            self.advance();
                            raw.push('\\');
                            raw.push(c as char);
                        }
                        Some(b'u') => {
                            let from = self.pos;
                            self.unicode_escape(false)?;
                            raw.push('\\');
                            raw.push_str(&self.src[from..self.pos]);
                        }
                        other => {
                            return Err(ParseError::InvalidEscape {
                                ch: other.map(|b| b as char),
                                pos: self.pos as u32,
                            });
                        }
                    }
                }
                Some(_) => {
                    match self.peek() {
                        Some(b'{') if !inner_text => open.push(self.pos as u32),
                        Some(b'}') if !inner_text => {
                            open.pop();
                        }
                        _ => {}
                    }
                    if let Some(ch) = self.advance_char() {
                        raw.push(ch);
                    }
                }
            }
        }
        Ok(Spanned {
            newline_before: false,
            node: Token::FStringLit(raw),
            span: Span::new(start, self.pos as u32),
        })
    }

    /// Reads `u{e9}`, after the backslash: the character with that number.
    /// `\u{0}` is one only on its own, since it ends a string in C.
    fn unicode_escape(&mut self, zero: bool) -> Result<char, ParseError> {
        let start = self.pos;
        self.advance(); // consume 'u'
        let digits = self.src[self.pos..]
            .strip_prefix('{')
            .and_then(|rest| rest.split_once('}'))
            .map(|(digits, _)| digits)
            .filter(|d| (1..=6).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_hexdigit()));
        let ch = digits
            .and_then(|d| u32::from_str_radix(d, 16).ok())
            .and_then(char::from_u32)
            .filter(|c| zero || *c != '\0');
        if let (Some(digits), Some(ch)) = (digits, ch) {
            for _ in 0..digits.len() + 2 {
                self.advance();
            }
            return Ok(ch);
        }
        let end = start + 1 + digits.map_or(0, |d| d.len() + 2);
        let (what, help) = match digits {
            Some("0" | "00" | "000" | "0000" | "00000" | "000000") => (
                "a string cannot hold the character 0",
                "it ends a string in the C libraries that programs use",
            ),
            Some(_) => (
                "this is not the number of a character",
                "characters go from 0 to 10ffff, without d800 to dfff",
            ),
            None => (
                "a `\\u` takes the number of a character in hexadecimal",
                "write it in braces, 1 to 6 digits: `\\u{e9}` is `é`",
            ),
        };
        Err(ParseError::rich(
            "E0003",
            crate::diagnostics::Diagnostic::error(what)
                .with_primary_span(start as u32 - 1, end as u32, None)
                .with_help(help),
        ))
    }

    fn lex_number(&mut self, start: u32) -> Result<Spanned<Token>, ParseError> {
        // Hexadecimal integer literal: 0x... or 0X...
        if self.peek() == Some(b'0') && (self.peek2() == Some(b'x') || self.peek2() == Some(b'X')) {
            self.advance(); // consume '0'
            self.advance(); // consume 'x'/'X'
            let hex_start = self.pos;
            while self
                .peek()
                .is_some_and(|b| b.is_ascii_hexdigit() || b == b'_')
            {
                self.advance();
            }
            let raw_hex = &self.src[hex_start..self.pos];
            let clean_hex: String = raw_hex.chars().filter(|c| *c != '_').collect();
            if clean_hex.is_empty() {
                return Err(ParseError::InvalidLiteral {
                    text: format!("0x{}", raw_hex),
                    span: Span::new(start, self.pos as u32),
                });
            }
            let value = u64::from_str_radix(&clean_hex, 16)
                .map(|u| u as i64)
                .map_err(|_| ParseError::InvalidLiteral {
                    text: self.src[start as usize..self.pos].to_owned(),
                    span: Span::new(start, self.pos as u32),
                })?;
            return Ok(Spanned {
                newline_before: false,
                node: Token::IntLit(value),
                span: Span::new(start, self.pos as u32),
            });
        }

        // Binary integer literal: 0b... or 0B...
        if self.peek() == Some(b'0') && (self.peek2() == Some(b'b') || self.peek2() == Some(b'B')) {
            self.advance(); // consume '0'
            self.advance(); // consume 'b'/'B'
            let bin_start = self.pos;
            while self
                .peek()
                .is_some_and(|b| b == b'0' || b == b'1' || b == b'_')
            {
                self.advance();
            }
            let raw_bin = &self.src[bin_start..self.pos];
            let clean_bin: String = raw_bin.chars().filter(|c| *c != '_').collect();
            if clean_bin.is_empty() {
                return Err(ParseError::InvalidLiteral {
                    text: format!("0b{}", raw_bin),
                    span: Span::new(start, self.pos as u32),
                });
            }
            let value = u64::from_str_radix(&clean_bin, 2)
                .map(|u| u as i64)
                .map_err(|_| ParseError::InvalidLiteral {
                    text: self.src[start as usize..self.pos].to_owned(),
                    span: Span::new(start, self.pos as u32),
                })?;
            return Ok(Spanned {
                newline_before: false,
                node: Token::IntLit(value),
                span: Span::new(start, self.pos as u32),
            });
        }

        while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'_') {
            self.advance();
        }
        let has_fraction =
            self.peek() == Some(b'.') && self.peek2().is_some_and(|b| b.is_ascii_digit());
        // `1e3` and `1e-12` are floats too, as in Rust and C. Before this an
        // exponent was only read after a fraction, so `1e-12` lexed as `1`
        // followed by the name `e`. A bare `e` with no digits is still a name.
        let is_float = has_fraction || self.exponent_follows();
        if is_float {
            if has_fraction {
                self.advance(); // consume '.'
                while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'_') {
                    self.advance();
                }
            }
            // Optional exponent: e/E followed by optional +/- and digits
            if self.peek().is_some_and(|b| b == b'e' || b == b'E') {
                self.advance();
                if self.peek().is_some_and(|b| b == b'+' || b == b'-') {
                    self.advance();
                }
                while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'_') {
                    self.advance();
                }
            }
            let text = &self.src[start as usize..self.pos];
            let clean_text: String = text.chars().filter(|c| *c != '_').collect();
            let value: f64 = clean_text.parse().map_err(|_| ParseError::InvalidLiteral {
                text: text.to_owned(),
                span: Span::new(start, self.pos as u32),
            })?;
            Ok(Spanned {
                newline_before: false,
                node: Token::FloatLit(value),
                span: Span::new(start, self.pos as u32),
            })
        } else {
            let text = &self.src[start as usize..self.pos];
            let clean_text: String = text.chars().filter(|c| *c != '_').collect();
            let node = match clean_text.parse::<u64>() {
                Ok(n) if n == 1 << 63 => Token::TwoTo63,
                Ok(n) if n < 1 << 63 => Token::IntLit(n as i64),
                Ok(n) => Token::BigInt(n),
                _ => {
                    return Err(ParseError::InvalidLiteral {
                        text: text.to_owned(),
                        span: Span::new(start, self.pos as u32),
                    })
                }
            };
            Ok(Spanned {
                newline_before: false,
                node,
                span: Span::new(start, self.pos as u32),
            })
        }
    }

    fn lex_ident_or_keyword(&mut self, start: u32) -> Spanned<Token> {
        while self
            .peek()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            self.advance();
        }
        let text = &self.src[start as usize..self.pos];
        let tok = match text {
            "def" => Token::Def,
            "val" => Token::Val,
            "var" => Token::Var,
            "let" => Token::Let,
            "return" => Token::Return,
            "if" => Token::If,
            "else" => Token::Else,
            "while" => Token::While,
            "loop" => Token::Loop,
            "break" => Token::Break,
            "continue" => Token::Continue,
            "record" => Token::Record,
            "bring" => Token::Bring,
            "when" => Token::When,
            "match" => Token::Match,
            "choice" => Token::Choice,
            "for" => Token::For,
            "in" => Token::In,
            "to" => Token::To,
            "spawn" => Token::Spawn,
            "par" => Token::Par,
            "async" => Token::Async,
            "await" => Token::Await,
            "const" => Token::Const,
            "type" => Token::Type,
            "trait" => Token::Trait,
            "impl" => Token::Impl,
            "pub" => Token::Pub,
            "extern" => Token::Extern,
            "model" => Token::Model,
            "effect" => Token::Effect,
            "with" => Token::With,

            "dyn" => Token::Dyn,
            "resume" => Token::Resume,
            "defer" => Token::Defer,
            "try" => Token::Try,
            "catch" => Token::Catch,
            "raise" => Token::Raise,
            "move" => Token::Move,
            "yield" => Token::Yield,
            "select" => Token::Select,
            "mod" => Token::Mod,
            "unsafe" => Token::Unsafe,
            "defmacro" => Token::DefMacro,
            "by" => Token::By,
            // "layer", "input", "output" are contextual — parsed as Ident inside model blocks
            "f32" => Token::F32,
            "f64" => Token::F64,
            "i32" => Token::I32,
            "i64" => Token::I64,
            "i8" => Token::I8,
            "u8" => Token::U8,
            "u32" => Token::U32,
            "u64" => Token::U64,
            "usize" => Token::Usize,
            "bool" => Token::Bool,
            "tensor" => Token::Tensor,
            "str" => Token::Str,
            "true" => Token::BoolLit(true),
            "false" => Token::BoolLit(false),
            _ => Token::Ident(text.to_owned()),
        };
        Spanned {
            newline_before: false,
            node: tok,
            span: Span::new(start, self.pos as u32),
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

/// The text of an f-string ends at `quote`, inside of the braces that begin at
/// `brace`.
fn open_brace(brace: u32, quote: u32) -> ParseError {
    ParseError::Diag {
        code: "E0001",
        diag: Box::new(
            Diagnostic::error("the text ends inside `{`, before its `}`")
                .with_code("E0001")
                .with_primary_span(quote, quote + 1, Some("this quote ends the text".into()))
                .with_secondary_span(brace, brace + 1, Some("this brace is still open".into()))
                .with_help("a text inside of the braces needs `\\\"` for its quotes, or a name of its own before: `val t = ..`"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: tokenize source and return the token nodes (without spans).
    fn toks(src: &str) -> Vec<Token> {
        Lexer::new(src)
            .tokenize()
            .expect("tokenize failed")
            .into_iter()
            .map(|s| s.node)
            .collect()
    }

    // -- Span tests -------------------------------------------------------

    #[test]
    fn span_merge() {
        let a = Span::new(2, 5);
        let b = Span::new(8, 12);
        let m = a.merge(b);
        assert_eq!(m.start, BytePos(2));
        assert_eq!(m.end, BytePos(12));
    }

    #[test]
    fn span_at_zero_length() {
        let s = Span::at(7);
        assert_eq!(s.start, BytePos(7));
        assert_eq!(s.end, BytePos(7));
    }

    // -- Keywords ---------------------------------------------------------

    #[test]
    fn lex_keywords() {
        let tokens = toks("def val var return if else while loop break continue");
        assert_eq!(tokens[0], Token::Def);
        assert_eq!(tokens[1], Token::Val);
        assert_eq!(tokens[2], Token::Var);
        assert_eq!(tokens[3], Token::Return);
        assert_eq!(tokens[4], Token::If);
        assert_eq!(tokens[5], Token::Else);
        assert_eq!(tokens[6], Token::While);
        assert_eq!(tokens[7], Token::Loop);
        assert_eq!(tokens[8], Token::Break);
        assert_eq!(tokens[9], Token::Continue);
    }

    #[test]
    fn lex_type_keywords() {
        let tokens = toks("f32 f64 i32 i64 bool tensor str");
        assert_eq!(tokens[0], Token::F32);
        assert_eq!(tokens[1], Token::F64);
        assert_eq!(tokens[2], Token::I32);
        assert_eq!(tokens[3], Token::I64);
        assert_eq!(tokens[4], Token::Bool);
        assert_eq!(tokens[5], Token::Tensor);
        assert_eq!(tokens[6], Token::Str);
    }

    #[test]
    fn lex_advanced_keywords() {
        let tokens = toks("record bring when choice for in spawn par async await const type trait impl pub extern");
        assert_eq!(tokens[0], Token::Record);
        assert_eq!(tokens[1], Token::Bring);
        assert_eq!(tokens[2], Token::When);
        assert_eq!(tokens[3], Token::Choice);
        assert_eq!(tokens[4], Token::For);
        assert_eq!(tokens[5], Token::In);
        assert_eq!(tokens[6], Token::Spawn);
        assert_eq!(tokens[7], Token::Par);
        assert_eq!(tokens[8], Token::Async);
        assert_eq!(tokens[9], Token::Await);
        assert_eq!(tokens[10], Token::Const);
        assert_eq!(tokens[11], Token::Type);
        assert_eq!(tokens[12], Token::Trait);
        assert_eq!(tokens[13], Token::Impl);
        assert_eq!(tokens[14], Token::Pub);
        assert_eq!(tokens[15], Token::Extern);
    }

    // -- Literals ---------------------------------------------------------

    #[test]
    fn lex_integer_literals() {
        let tokens = toks("0 42 1_000_000 0x16 0xDEADBEEF 0b1010 0x0539");
        assert_eq!(tokens[0], Token::IntLit(0));
        assert_eq!(tokens[1], Token::IntLit(42));
        assert_eq!(tokens[2], Token::IntLit(1000000));
        assert_eq!(tokens[3], Token::IntLit(0x16));
        assert_eq!(tokens[4], Token::IntLit(0xDEADBEEF));
        assert_eq!(tokens[5], Token::IntLit(10));
        assert_eq!(tokens[6], Token::IntLit(1337));
    }

    #[test]
    fn lex_float_literals() {
        let tokens = toks("3.14 0.5 1.0e10 2.5E3");
        let expected = 314.0 / 100.0;
        assert!(matches!(tokens[0], Token::FloatLit(v) if (v - expected).abs() < 1e-10));
        assert!(matches!(tokens[1], Token::FloatLit(v) if (v - 0.5).abs() < 1e-10));
        assert!(matches!(tokens[2], Token::FloatLit(v) if (v - 1.0e10).abs() < 1e5));
        assert!(matches!(tokens[3], Token::FloatLit(v) if (v - 2.5e3).abs() < 1e-10));
    }

    #[test]
    fn lex_exponent_without_fraction() {
        let tokens = toks("1e3 1e-12 4E+2 7_0e1");
        assert_eq!(tokens[0], Token::FloatLit(1000.0));
        assert_eq!(tokens[1], Token::FloatLit(1e-12));
        assert_eq!(tokens[2], Token::FloatLit(400.0));
        assert_eq!(tokens[3], Token::FloatLit(700.0));
        // No digits after `e`: the integer stays an integer and `e` a name.
        let tokens = toks("2 e 3e x1e2");
        assert_eq!(tokens[0], Token::IntLit(2));
        assert_eq!(tokens[1], Token::Ident("e".into()));
        assert_eq!(tokens[2], Token::IntLit(3));
        assert_eq!(tokens[3], Token::Ident("e".into()));
        assert_eq!(tokens[4], Token::Ident("x1e2".into()));
    }

    #[test]
    fn lex_bool_literals() {
        let tokens = toks("true false");
        assert_eq!(tokens[0], Token::BoolLit(true));
        assert_eq!(tokens[1], Token::BoolLit(false));
    }

    #[test]
    fn lex_string_literal() {
        let tokens = toks(r#""hello world""#);
        assert_eq!(tokens[0], Token::StringLit("hello world".into()));
    }

    #[test]
    fn lex_string_literal_keeps_unicode() {
        let tokens = toks(r#""hello ޒ world""#);
        assert_eq!(tokens[0], Token::StringLit("hello ޒ world".into()));
    }

    #[test]
    fn lex_string_escape_sequences() {
        let tokens = toks(r#""line1\nline2\ttab\\backslash\"quote""#);
        assert_eq!(
            tokens[0],
            Token::StringLit("line1\nline2\ttab\\backslash\"quote".into())
        );
    }

    #[test]
    fn lex_fstring() {
        let tokens = toks(r#"f"hello {name}""#);
        assert_eq!(tokens[0], Token::FStringLit("hello {name}".into()));
    }

    // -- Punctuation and operators ----------------------------------------

    #[test]
    fn lex_two_char_operators() {
        let tokens = toks("-> == != <= >= => && || .. ..=");
        assert_eq!(tokens[0], Token::Arrow);
        assert_eq!(tokens[1], Token::EqEq);
        assert_eq!(tokens[2], Token::NotEq);
        assert_eq!(tokens[3], Token::LtEq);
        assert_eq!(tokens[4], Token::GtEq);
        assert_eq!(tokens[5], Token::FatArrow);
        assert_eq!(tokens[6], Token::AmpAmp);
        assert_eq!(tokens[7], Token::PipePipe);
        assert_eq!(tokens[8], Token::DotDot);
        assert_eq!(tokens[9], Token::DotDotEq);
    }

    #[test]
    fn lex_single_char_punctuation() {
        let tokens = toks("( ) { } [ ] < > , : ; = + - * / % ! . | ? @");
        assert_eq!(tokens[0], Token::LParen);
        assert_eq!(tokens[1], Token::RParen);
        assert_eq!(tokens[2], Token::LBrace);
        assert_eq!(tokens[3], Token::RBrace);
        assert_eq!(tokens[4], Token::LBracket);
        assert_eq!(tokens[5], Token::RBracket);
        assert_eq!(tokens[6], Token::LAngle);
        assert_eq!(tokens[7], Token::RAngle);
        assert_eq!(tokens[8], Token::Comma);
        assert_eq!(tokens[9], Token::Colon);
        assert_eq!(tokens[10], Token::Semi);
        assert_eq!(tokens[11], Token::Eq);
        assert_eq!(tokens[12], Token::Plus);
        assert_eq!(tokens[13], Token::Minus);
        assert_eq!(tokens[14], Token::Star);
        assert_eq!(tokens[15], Token::Slash);
        assert_eq!(tokens[16], Token::Percent);
        assert_eq!(tokens[17], Token::Bang);
        assert_eq!(tokens[18], Token::Dot);
        assert_eq!(tokens[19], Token::Pipe);
        assert_eq!(tokens[20], Token::Question);
        assert_eq!(tokens[21], Token::At);
    }

    // -- Comments ---------------------------------------------------------

    #[test]
    fn lex_skips_line_comments() {
        let tokens = toks("def // this is a comment\nmain");
        assert_eq!(tokens[0], Token::Def);
        assert_eq!(tokens[1], Token::Ident("main".into()));
        assert_eq!(tokens[2], Token::Eof);
    }

    #[test]
    fn lex_skips_block_comments_with_unicode() {
        let tokens = toks("def /* ޒ nested-ish text */ main");
        assert_eq!(tokens[0], Token::Def);
        assert_eq!(tokens[1], Token::Ident("main".into()));
        assert_eq!(tokens[2], Token::Eof);
    }

    // -- Identifiers ------------------------------------------------------

    #[test]
    fn lex_identifiers() {
        let tokens = toks("foo _bar baz_123 CamelCase");
        assert_eq!(tokens[0], Token::Ident("foo".into()));
        assert_eq!(tokens[1], Token::Ident("_bar".into()));
        assert_eq!(tokens[2], Token::Ident("baz_123".into()));
        assert_eq!(tokens[3], Token::Ident("CamelCase".into()));
    }

    // -- Complex expressions ----------------------------------------------

    #[test]
    fn lex_function_definition() {
        let tokens = toks("def add(a: i64, b: i64) -> i64 { a + b }");
        assert_eq!(tokens[0], Token::Def);
        assert_eq!(tokens[1], Token::Ident("add".into()));
        assert_eq!(tokens[2], Token::LParen);
        assert_eq!(tokens[3], Token::Ident("a".into()));
        assert_eq!(tokens[4], Token::Colon);
        assert_eq!(tokens[5], Token::I64);
        assert_eq!(tokens[6], Token::Comma);
    }

    // -- Error conditions -------------------------------------------------

    #[test]
    fn lex_unterminated_string_is_err() {
        let result = Lexer::new(r#""hello"#).tokenize();
        assert!(result.is_err());
    }

    #[test]
    fn lex_invalid_escape_is_err() {
        let result = Lexer::new(r#""\z""#).tokenize();
        assert!(result.is_err());
    }

    #[test]
    fn lex_unrecognized_char_is_err() {
        let result = Lexer::new("def main() { # }").tokenize();
        assert!(result.is_err());
    }

    // -- EOF token --------------------------------------------------------

    #[test]
    fn lex_empty_source() {
        let tokens = toks("");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0], Token::Eof);
    }

    #[test]
    fn lex_whitespace_only() {
        let tokens = toks("   \n\t  ");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0], Token::Eof);
    }

    // -- Token Display ----------------------------------------------------

    #[test]
    fn token_display() {
        assert_eq!(format!("{}", Token::Def), "def");
        assert_eq!(format!("{}", Token::Arrow), "->");
        assert_eq!(format!("{}", Token::IntLit(42)), "42");
        assert_eq!(format!("{}", Token::BoolLit(true)), "true");
        assert_eq!(format!("{}", Token::StringLit("hi".into())), "\"hi\"");
        assert_eq!(format!("{}", Token::Eof), "<eof>");
    }
}
