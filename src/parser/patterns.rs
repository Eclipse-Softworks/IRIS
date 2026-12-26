//! Patterns: one grammar wherever one is written (`when`, `if let`,
//! `while let`, `val`).
//!
//! ```text
//! pattern  ::= one { "|" one }
//! one      ::= "_" | NAME [ "@" pattern ] | literal [ "..=" literal ]
//!            | "none" | ("some" | "ok" | "err") "(" pattern ")"
//!            | path [ "(" [ pattern { "," pattern } ] ")" ]
//!            | path "{" [ NAME [ ":" pattern ] { "," .. } ] "}"
//!            | "(" pattern { "," pattern } ")"
//!            | "[" { pattern "," } [ ".." [ NAME ] ] "]"
//! ```
//!
//! A name that starts with a lower-case letter binds what it stands for. One
//! that starts with an upper-case letter is a variant of the choice matched
//! there or a constant if there is one (`compiler::resolve_patterns`).

use super::{soft_keyword_name, Parser};
use crate::error::ParseError;
use crate::parser::ast::{AstExpr, AstStmt, AstWhenArm, AstWhenPattern, Ident, PatternNumber};
use crate::parser::lexer::{Span, Token};

/// Whether `name` may stand for a variant or a constant in a pattern.
pub(crate) fn names_a_value(name: &str) -> bool {
    name.starts_with(char::is_uppercase)
}

fn is_name(token: &Token) -> bool {
    matches!(token, Token::Ident(_)) || soft_keyword_name(token).is_some()
}

/// The number, text or truth value a pattern compares with.
enum Literal {
    Int(PatternNumber),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl Parser<'_> {
    pub(super) fn parse_pattern(&mut self) -> Result<AstWhenPattern, ParseError> {
        let first = self.parse_one_pattern()?;
        if !matches!(self.peek_tok(), Token::Pipe) {
            return Ok(first);
        }
        let mut any = vec![first];
        while matches!(self.peek_tok(), Token::Pipe) {
            self.advance();
            any.push(self.parse_one_pattern()?);
        }
        Ok(AstWhenPattern::Or(any))
    }

    /// The pattern and where it is written.
    pub(super) fn parse_pattern_at(&mut self) -> Result<(AstWhenPattern, Span), ParseError> {
        let start = self.current_span();
        let pattern = self.parse_pattern()?;
        Ok((pattern, self.span_since(start)))
    }

    /// From `start` to the end of the last token read.
    fn span_since(&self, start: Span) -> Span {
        Span::new(start.start.0, self.tokens[self.pos.max(1) - 1].span.end.0)
    }

    fn parse_one_pattern(&mut self) -> Result<AstWhenPattern, ParseError> {
        if self.depth >= super::MAX_PARSER_DEPTH {
            return Err(ParseError::RecursionLimitExceeded {
                context: "pattern".to_string(),
                span: self.current_span(),
            });
        }
        self.depth += 1;
        let pattern = self.parse_one_pattern_here();
        self.depth -= 1;
        pattern
    }

    fn parse_one_pattern_here(&mut self) -> Result<AstWhenPattern, ParseError> {
        match self.peek_tok() {
            name if is_name(name) => self.parse_named_pattern(),
            Token::LParen => {
                self.advance();
                let (mut parts, comma) = self.pattern_list(&Token::RParen, Self::parse_pattern)?;
                self.expect(&Token::RParen)?;
                // `(p)` is `p`; `(p,)` is a tuple of one.
                Ok(match parts.len() {
                    1 if !comma => parts.remove(0),
                    _ => AstWhenPattern::Tuple(parts),
                })
            }
            Token::LBracket => {
                self.advance();
                let mut rest = None;
                let (prefix, _) = self.pattern_list(&Token::RBracket, |p| {
                    if !matches!(p.peek_tok(), Token::DotDot) {
                        return p.parse_pattern().map(Some);
                    }
                    p.advance();
                    rest = Some(match is_name(p.peek_tok()) {
                        true => p.expect_ident()?.name,
                        false => "_".to_string(),
                    });
                    let after = match p.peek_tok() {
                        Token::Comma => p.peek_next_tok(),
                        next => next,
                    };
                    if !matches!(after, Token::RBracket) {
                        return Err(p.unexpected("`]`: `..` stands for the rest of the list"));
                    }
                    Ok(None)
                })?;
                self.expect(&Token::RBracket)?;
                Ok(AstWhenPattern::Slice {
                    prefix: prefix.into_iter().flatten().collect(),
                    rest,
                })
            }
            _ => self.parse_literal_pattern(),
        }
    }

    /// What `one` reads, up to `close`, and whether a comma came last.
    fn pattern_list<T>(
        &mut self,
        close: &Token,
        mut one: impl FnMut(&mut Self) -> Result<T, ParseError>,
    ) -> Result<(Vec<T>, bool), ParseError> {
        let mut parts = Vec::new();
        let mut comma = false;
        while self.peek_tok() != close {
            if !parts.is_empty() && !comma {
                return Err(self.unexpected(&format!("`,` or `{close}`")));
            }
            parts.push(one(self)?);
            comma = matches!(self.peek_tok(), Token::Comma);
            if comma {
                self.advance();
            }
        }
        Ok((parts, comma))
    }

    fn unexpected(&self, expected: &str) -> ParseError {
        ParseError::UnexpectedToken {
            expected: expected.to_owned(),
            found: format!("{}", self.peek_tok()),
            span: self.current_span(),
        }
    }

    /// `x`, `x @ p`, `some(p)`, `none`, `Choice.Variant(p)`, `Record { x: p }`.
    fn parse_named_pattern(&mut self) -> Result<AstWhenPattern, ParseError> {
        let Ident { name, span } = self.expect_ident()?;
        if name == "_" {
            return Ok(AstWhenPattern::Wildcard);
        }
        if matches!(self.peek_tok(), Token::At) {
            self.advance();
            let pattern = Box::new(self.parse_pattern()?);
            return Ok(AstWhenPattern::Binding {
                name,
                pattern,
                span: self.span_since(span),
            });
        }
        if matches!(name.as_str(), "some" | "ok" | "err")
            && matches!(self.peek_tok(), Token::LParen)
        {
            self.advance();
            let binding = match self.peek_tok() {
                Token::RParen => None,
                _ => Some(self.parse_payload()?),
            };
            self.expect(&Token::RParen)?;
            return Ok(match name.as_str() {
                "some" => AstWhenPattern::OptionSome { binding },
                "ok" => AstWhenPattern::ResultOk { binding },
                _ => AstWhenPattern::ResultErr { binding },
            });
        }
        if name == "none" && !matches!(self.peek_tok(), Token::Dot) {
            return Ok(AstWhenPattern::OptionNone);
        }
        let mut path = vec![name];
        while matches!(self.peek_tok(), Token::Dot) {
            self.advance();
            path.push(self.expect_ident()?.name);
        }
        if matches!(self.peek_tok(), Token::LBrace) {
            self.advance();
            let (fields, _) = self.pattern_list(&Token::RBrace, Self::parse_field_pattern)?;
            self.expect(&Token::RBrace)?;
            return Ok(AstWhenPattern::Struct {
                struct_name: path.join("__"),
                fields,
                span: self.span_since(span),
            });
        }
        let variant_name = path.pop().unwrap_or_default();
        let bindings = if matches!(self.peek_tok(), Token::LParen) {
            self.advance();
            let (names, _) = self.pattern_list(&Token::RParen, Self::parse_payload)?;
            self.expect(&Token::RParen)?;
            names
        } else {
            Vec::new()
        };
        Ok(AstWhenPattern::EnumVariant {
            enum_name: path.join("__"),
            variant_name,
            bindings,
        })
    }

    /// `x: p`, or `x` alone, which binds the field's value to its name.
    fn parse_field_pattern(&mut self) -> Result<(String, AstWhenPattern), ParseError> {
        let field = self.expect_ident()?;
        if matches!(self.peek_tok(), Token::Colon) {
            self.advance();
            return Ok((field.name, self.parse_pattern()?));
        }
        let named = AstWhenPattern::Binding {
            name: field.name.clone(),
            pattern: Box::new(AstWhenPattern::Wildcard),
            span: field.span,
        };
        Ok((field.name, named))
    }

    /// The name a payload is bound to. A pattern of its own gets a name here
    /// and is matched by a `when` on that name (`nested_patterns`).
    fn parse_payload(&mut self) -> Result<String, ParseError> {
        let (pattern, span) = self.parse_pattern_at()?;
        Ok(match pattern {
            AstWhenPattern::Wildcard => "_".to_string(),
            AstWhenPattern::EnumVariant {
                enum_name,
                variant_name,
                bindings,
            } if enum_name.is_empty() && bindings.is_empty() && !names_a_value(&variant_name) => {
                variant_name
            }
            pattern => self.nested.add(pattern, span),
        })
    }

    fn parse_literal_pattern(&mut self) -> Result<AstWhenPattern, ParseError> {
        let start = self.current_span();
        let Some(low) = self.parse_literal() else {
            return Err(self.unexpected(
                "a pattern: a name, a literal, `_`, `some(..)`, `Choice.Variant(..)`, \
                 `Record { .. }`, `(..)` or `[..]`",
            ));
        };
        if !matches!(self.peek_tok(), Token::DotDotEq) {
            return Ok(match low {
                Literal::Int(n) => AstWhenPattern::IntLit(n),
                Literal::Float(f) => AstWhenPattern::FloatLit(f),
                Literal::Bool(b) => AstWhenPattern::BoolLit(b),
                Literal::Str(s) => AstWhenPattern::StringLit(s),
            });
        }
        self.advance();
        let at = self.pos;
        let high = self.parse_literal();
        let empty = |this: &Self| ParseError::InvalidLiteral {
            text: "a range whose end is below its start: it matches nothing".to_owned(),
            span: this.span_since(start),
        };
        match (low, high) {
            // Bits are ordered by the type they are of.
            (Literal::Int(lo), Some(Literal::Int(hi)))
                if lo.value <= hi.value || lo.bits || hi.bits =>
            {
                Ok(AstWhenPattern::Range { lo, hi })
            }
            (Literal::Float(lo), Some(Literal::Float(hi))) if lo <= hi => {
                Ok(AstWhenPattern::FloatRange { lo, hi })
            }
            (Literal::Int(_), Some(Literal::Int(_)))
            | (Literal::Float(_), Some(Literal::Float(_))) => Err(empty(self)),
            (low, _) => {
                self.pos = at;
                Err(self.unexpected(match low {
                    Literal::Int(_) => "a whole number, where the range ends",
                    Literal::Float(_) => "a number with a fraction, where the range ends",
                    _ => "`=>`: a range is between two numbers",
                }))
            }
        }
    }

    fn parse_literal(&mut self) -> Option<Literal> {
        let negative = matches!(self.peek_tok(), Token::Minus);
        let literal = match self.peek_at(usize::from(negative)) {
            Token::IntLit(n) | Token::CharLit(n) if negative => {
                Literal::Int(PatternNumber::new(-i128::from(*n)))
            }
            Token::IntLit(n) | Token::CharLit(n) => Literal::Int(PatternNumber::read(*n)),
            Token::TwoTo63 => {
                let n = 1 << 63;
                Literal::Int(PatternNumber::new(if negative { -n } else { n }))
            }
            Token::BigInt(n) if !negative => Literal::Int(PatternNumber::new(i128::from(*n))),
            Token::FloatLit(f) if negative => Literal::Float(-f),
            Token::FloatLit(f) => Literal::Float(*f),
            Token::BoolLit(b) if !negative => Literal::Bool(*b),
            Token::StringLit(s) if !negative => Literal::Str(s.clone()),
            _ => return None,
        };
        if negative {
            self.advance();
        }
        self.advance();
        Some(literal)
    }

    /// Whether `val` is followed by a pattern rather than a name or a list of
    /// names in parentheses.
    pub(super) fn at_binding_pattern(&self) -> bool {
        match self.peek_tok() {
            Token::Ident(name) if name == "none" => !matches!(self.peek_next_tok(), Token::Dot),
            Token::Ident(name) if name == "_" => false,
            Token::Ident(_) => matches!(
                self.peek_next_tok(),
                Token::Dot | Token::LParen | Token::LBrace | Token::At
            ),
            Token::LBracket => true,
            Token::LParen => {
                let mut at = 1;
                while is_name(self.peek_at(at)) {
                    at += 1;
                    if !matches!(self.peek_at(at), Token::Comma) {
                        break;
                    }
                    at += 1;
                }
                !matches!(self.peek_at(at), Token::RParen)
            }
            _ => false,
        }
    }

    /// `_ => panic(..)`, for what `pattern` of a `let` or `for` does not fit.
    pub(super) fn unfitting_pattern(
        &self,
        pattern: &AstWhenPattern,
        of: &str,
        span: Span,
    ) -> AstWhenArm {
        let expected = self.nested.describe(pattern);
        let otherwise = AstExpr::Call {
            callee: Ident {
                name: "panic".to_string(),
                span,
            },
            args: vec![AstExpr::StringLit {
                value: format!("{of} pattern mismatch: expected {expected}"),
                span,
            }],
            named_args: vec![],
            span,
        };
        AstWhenArm::new(AstWhenPattern::Wildcard, otherwise, span, span)
    }

    /// `val pattern = value`: `val (a, b) = when value { pattern => (a, b),
    /// _ => panic(..) }`, for the names `a`, `b` the pattern binds.
    pub(super) fn parse_binding_pattern(
        &mut self,
        start: Span,
        is_var: bool,
    ) -> Result<AstStmt, ParseError> {
        let (pattern, at) = self.parse_pattern_at()?;
        self.expect(&Token::Eq)?;
        let value = self.parse_expr()?;
        let end = self.end_statement()?.unwrap_or(value.span());
        let span = start.merge(end);
        let name = |name: &str| Ident {
            name: name.to_string(),
            span: at,
        };
        let names: Vec<Ident> = self
            .nested
            .bound_names(&pattern)
            .iter()
            .map(|n| name(n))
            .collect();
        let gives = match names.as_slice() {
            [] => AstExpr::IntLit { value: 0, span },
            [one] => AstExpr::Ident(one.clone()),
            // Types are kept by span: only the tuple has one of its own.
            many => AstExpr::Tuple {
                elements: many
                    .iter()
                    .map(|n| {
                        AstExpr::Ident(Ident {
                            name: n.name.clone(),
                            span: Span::at(at.start.0),
                        })
                    })
                    .collect(),
                span: at,
            },
        };
        let mut arms = vec![AstWhenArm::new(pattern.clone(), gives, at, at)];
        if !self.nested.always_fits(&pattern) {
            arms.push(self.unfitting_pattern(&pattern, "let", span));
        }
        let init = Box::new(AstExpr::When {
            scrutinee: Box::new(value),
            arms: self.nested.settle(arms),
            span,
        });
        Ok(match names.len() {
            0 => AstStmt::Expr(init),
            1 => AstStmt::Let {
                name: names.into_iter().next().unwrap_or_else(|| name("_")),
                ty: None,
                init,
                is_var,
                span,
            },
            _ => AstStmt::LetTuple {
                names,
                init,
                is_var,
                span,
            },
        })
    }
}
