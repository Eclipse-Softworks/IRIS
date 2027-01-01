//! Recognise other languages' spellings only after a syntax error. In
//! particular, names like `switch` and `not` remain ordinary identifiers.

use super::{
    ends_a_value, in_condition, in_def_header, Diagnostic, Edit, Fix, Span, Spanned, Token,
};
use crate::parser::parse::skip_balanced_tokens;

fn at(span: Span, message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(message.into()).with_primary_span(span.start.0, span.end.0, None)
}

fn change(span: Span, message: &str, text: &str) -> Diagnostic {
    at(span, message).with_fix(Fix::replace(
        format!("use `{text}`"),
        span.start.0,
        span.end.0,
        text,
    ))
}

fn edit(span: Span, text: &str) -> Edit {
    Edit {
        start: span.start.0,
        end: span.end.0,
        replacement: text.into(),
    }
}

fn paired(message: &str, a: Edit, b: Edit) -> Fix {
    Fix {
        message: message.into(),
        edits: vec![a, b],
    }
}

pub(super) fn suggest(
    source: &str,
    ts: &[Spanned<Token>],
    i: usize,
    expected: &str,
) -> Option<Diagnostic> {
    use Token::*;
    let here = ts[i].span;
    let node = |j: usize| ts.get(j).map(|t| &t.node);
    let prev = |n| i.checked_sub(n).and_then(node);
    let after = node(i + 1);
    match &ts[i].node {
        LAngle | LBracket if matches!(prev(1), Some(Ident(_))) && prev(2) == Some(&Choice) => {
            // SPEC 3.7. Unlike a record, a choice requires concrete payload types.
            return Some(at(here, "`choice` takes no type parameters. Use a concrete payload, as in `choice Boxed { Value(i64) }`"));
        }
        LAngle
            if matches!(prev(1), Some(Ident(_)))
                && matches!(prev(2), Some(Def | Record | Trait)) =>
        {
            let mut d = at(
                here,
                "IRIS writes type parameters in square brackets, as in `id[T]`",
            );
            if let Some(end) = skip_balanced_tokens(ts, i, &LAngle, &RAngle) {
                d = d.with_fix(paired(
                    "use square brackets",
                    edit(here, "["),
                    edit(ts[end - 1].span, "]"),
                ));
            }
            return Some(d);
        }
        LBracket if expected == "'<'" && matches!(prev(1), Some(Ident(w)) if w == "list") => {
            let mut d = at(
                ts[i - 1].span,
                "write a list type as `list<T>`, for example `list<i64>`",
            );
            if let Some(end) = skip_balanced_tokens(ts, i, &LBracket, &RBracket) {
                d = d.with_fix(paired(
                    "use angle brackets",
                    edit(here, "<"),
                    edit(ts[end - 1].span, ">"),
                ));
            }
            return Some(d);
        }
        Colon if expected == "'{'" && in_def_header(ts, i) => {
            if matches!(prev(1), Some(RParen))
                && ts
                    .get(i + 1)
                    .is_some_and(|t| !t.newline_before && t.node != Eof)
            {
                let arrow = if ts[i - 1].span.end == here.start {
                    " ->"
                } else {
                    "->"
                };
                return Some(change(here, "write `->` before the return type", arrow));
            }
            return Some(at(
                here,
                "enclose the function body in `{ }`, as in `def main() -> i64 { 0 }`",
            ));
        }
        Eq if prev(1) == Some(&EqEq) && ts[i - 1].span.end == here.start => {
            return Some(change(
                ts[i - 1].span.merge(here),
                "IRIS compares values with `==`",
                "==",
            ));
        }
        RAngle
            if prev(1) == Some(&RAngle)
                && after == Some(&RAngle)
                && ts[i - 1].span.end == here.start
                && ts[i + 1].span.start == here.end =>
        {
            return Some(at(ts[i-1].span.merge(ts[i+1].span),
 "use `shr(8, 1)` for a right shift. `shr` keeps the sign of an `i64`, unlike Java's `>>>`",
));
        }
        In if prev(2) == Some(&LParen) && prev(3) == Some(&For) => {
            return for_loop(ts, i - 2, true);
        }
        In if in_condition(ts, i) => {
            return Some(at(
                here,
                "test list membership with `if list_contains(items, x) { .. }`",
            ))
        }
        Ident(w) if w == "is" && matches!(after, Some(Ident(n)) if n == "none") => {
            return Some(at(here, "test an option with `if is_none(a) { .. }`"))
        }
        Ident(w)
            if w == "as" && prev(1).is_some_and(ends_a_value) && after.is_some_and(numeric) =>
        {
            return Some(change(
                here,
                "IRIS converts numbers with `to`, as in `1 to f64`",
                "to",
            ))
        }
        Str if after == Some(&LParen) => {
            return Some(change(
                here,
                "convert a value to text with `to_str(3)`",
                "to_str",
            ))
        }
        t if numeric(t) && after == Some(&LParen) => return conversion(ts, i),
        _ => {}
    }
    if prev(1) == Some(&LParen) && prev(2) == Some(&For) {
        return for_loop(ts, i - 1, false);
    }
    if prev(1) == Some(&Question)
        && ts[i..]
            .iter()
            .take_while(|t| !matches!(t.node, Semi | RBrace | LBrace))
            .any(|t| t.node == Colon)
    {
        return Some(at(
            ts[i - 1].span,
            "IRIS has no `? :` operator. `if` is an expression, as in `if true { 1 } else { 2 }`",
        ));
    }
    preceding_word(source, ts, i)
}

fn preceding_word(source: &str, ts: &[Spanned<Token>], i: usize) -> Option<Diagnostic> {
    use Token::*;
    let here = ts[i].span;
    let after = ts.get(i + 1).map(|t| &t.node);
    let p = ts.get(i.checked_sub(1)?)?;
    let word = match &p.node {
        Ident(w) => w.as_str(),
        Raise if matches!(ts[i].node, StringLit(_) | FStringLit(_)) => "raise",
        _ => return None,
    };
    // Tighten spacing only across whitespace. Never erase a comment.
    let prefix = if source
        .get(p.span.end.0 as usize..here.start.0 as usize)?
        .trim()
        .is_empty()
    {
        Span {
            start: p.span.start,
            end: here.start,
        }
    } else {
        p.span
    };
    let d = match word {
        "not" => change(prefix, "IRIS writes `not` as `!`", "!"),
        "mut" if i >= 2 && ts[i - 2].node == Let && matches!(ts[i].node, Ident(_)) => {
            let start = ts[i - 2].span;
            at(
                start,
                "declare a mutable variable with `var`, as in `var x = 1`",
            )
            .with_fix(paired("use `var`", edit(start, "var"), edit(prefix, "")))
        }
        "throw" | "raise" => at(
            p.span,
            format!(
                "to report an error without `{word}`, return `err(\"no\")` from a function \
                     returning `result<T, str>`. `?` passes the error on"
            ),
        ),
        "switch" => change(
            p.span,
            "IRIS matches a value with `when`, as in `when x { 1 => 2, _ => 3 }`",
            "when",
        ),
        "do" if ts[i].node == LBrace
            && skip_balanced_tokens(ts, i, &LBrace, &RBrace)
                .is_some_and(|end| ts.get(end).is_some_and(|t| t.node == While)) =>
        {
            at(
                p.span,
                "write a `do` loop as `loop { ..; if !(cond) { break } }`",
            )
        }
        "new" if matches!(ts[i].node, Ident(_)) => at(
            p.span,
            "construct a record by naming its fields, as in `P { x: 1 }`. Omit `new`",
        ),
        "lambda" => at(p.span, "write a `lambda` as `|x: i64| x + 1`"),
        "foreach" if after == Some(&In) => change(
            p.span,
            "IRIS iterates with `for`, as in `for x in xs { .. }`",
            "for",
        ),
        "unless" | "until" => {
            let (keyword, example) = if word == "unless" {
                ("if !", "if !done")
            } else {
                ("while !", "while !done")
            };
            let message = format!("write `{word} done` as `{example}`");
            if after == Some(&LBrace) {
                change(prefix, &message, keyword)
            } else {
                at(p.span, message)
                    .with_help("wrap a compound condition in parentheses before negating it")
            }
        }
        _ => return None,
    };
    Some(d)
}

fn for_loop(ts: &[Spanned<Token>], open: usize, range: bool) -> Option<Diagnostic> {
    use Token::*;
    let end = skip_balanced_tokens(ts, open, &LParen, &RParen)?;
    if ts.get(end)?.node != LBrace || (!range && !ts[open..end].iter().any(|t| t.node == Semi)) {
        return None;
    }
    let span = ts[open].span;
    let mut d = at(span, "write a range loop as `for i in 0..3 { .. }`");
    if range {
        let space = if ts[open - 1].span.end == span.start {
            " "
        } else {
            ""
        };
        d = d.with_fix(paired(
            "remove the parentheses",
            edit(span, space),
            edit(ts[end - 1].span, ""),
        ));
    }
    Some(d)
}

fn numeric(t: &Token) -> bool {
    use Token::*;
    matches!(t, I8 | U8 | I32 | U32 | I64 | U64 | Usize | F32 | F64)
}

fn conversion(ts: &[Spanned<Token>], i: usize) -> Option<Diagnostic> {
    use Token::*;
    let end = skip_balanced_tokens(ts, i + 1, &LParen, &RParen)?;
    let args = &ts[i + 2..end - 1];
    let ty = &ts[i].node;
    let d = at(
        ts[i].span,
        format!("IRIS converts numbers with `to`, as in `1 to {ty}`"),
    );
    if args.is_empty() || args.iter().any(|t| t.node == Comma) {
        return Some(d);
    }
    // A cast binds more tightly than addition. Keep the parentheses around
    // expressions, and retain any comments between the type and argument.
    let bare = args.len() == 1
        && matches!(args[0].node, IntLit(_) | FloatLit(_) | Ident(_))
        && ts[i].span.end == ts[i + 1].span.start;
    let remove = if bare {
        ts[i].span.merge(ts[i + 1].span)
    } else {
        ts[i].span
    };
    let close = ts[end - 1].span;
    let suffix = if bare { close } else { Span::at(close.end.0) };
    Some(d.with_fix(paired(
        "use a postfix conversion",
        edit(remove, ""),
        edit(suffix, &format!(" to {ty}")),
    )))
}
