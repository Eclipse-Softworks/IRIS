//! Which values the arms of a `when` leave out (E0210).
//!
//! The arms are rows of patterns, one column for each value matched. A column
//! is taken apart by what its type offers: for each variant of a choice (or
//! `some`/`none`, `true`/`false`, a stretch of numbers, a length of list), the
//! rows that fit it are asked in turn about its parts. A value no row fits is
//! the answer (Maranget, "Warnings for pattern matching", 2007).

use crate::diagnostics::Diagnostic;
use crate::parser::ast::AstWhenPattern;

/// A pattern as far as coverage goes: no names, and each case by its place in
/// the type.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Pat {
    Any,
    /// A variant of a choice; `some`, `none`; `ok`, `err`; `false`, `true`.
    Case(usize, Vec<Pat>),
    /// Every part of a tuple, a record or a fixed array.
    All(Vec<Pat>),
    Numbers(i128, i128),
    /// A text or a fraction: never all there are.
    One(String),
    Items(Vec<Pat>, bool),
    Or(Vec<Pat>),
}

/// What a type `T` is made of.
pub(super) enum Shape<T> {
    /// By name, with the parts each holds.
    Cases(Vec<(String, Vec<T>)>),
    Tuple(Vec<T>),
    Record(String, Vec<(String, T)>),
    Array(T, usize),
    Numbers(i128, i128),
    /// Texts and fractions, with some of each to give as an example.
    Endless(&'static [&'static str]),
    List(T),
    /// Nothing is known of it: only what fits anything covers it.
    Unknown,
}

/// A value that no row fits, as a pattern.
#[derive(Clone, Debug)]
struct Left {
    text: String,
    /// One of many: `3`, for a `when` on numbers.
    example: bool,
}

impl Left {
    fn any() -> Self {
        Left::of("_")
    }

    fn of(text: &str) -> Self {
        Left {
            text: text.to_string(),
            example: false,
        }
    }

    fn list(open: &str, parts: &[Left], close: &str) -> Self {
        let texts: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
        Left {
            text: format!("{open}{}{close}", texts.join(", ")),
            example: parts.iter().any(|p| p.example),
        }
    }
}

/// Values that no arm takes.
pub(super) struct Missing {
    /// As patterns.
    pub(super) values: Vec<Value>,
    /// Whether these are only some of them: `3`, for a `when` on numbers.
    pub(super) example: bool,
}

pub(super) struct Value {
    pub(super) text: String,
    /// What it is made of, for a tuple.
    pub(super) parts: Vec<String>,
}

/// The values of type `ty` that none of `rows` fits: each case left out, or
/// one value where the type has no cases.
pub(super) fn missing<T: Clone>(
    rows: Vec<Pat>,
    ty: &T,
    shape: &mut dyn FnMut(&T) -> Shape<T>,
) -> Option<Missing> {
    let mut search = Search { shape, steps: 0 };
    let rows: Vec<Vec<Pat>> = rows.into_iter().map(|p| vec![p]).collect();
    let mut left: Vec<(Left, Vec<Left>)> = Vec::new();
    match (search.shape)(ty) {
        Shape::Cases(cases) => {
            for (i, (name, parts)) in cases.iter().enumerate() {
                if let Some(parts) = search.left(&of_case(&rows, i, parts.len()), parts) {
                    left.push((show_case(name, &parts), Vec::new()));
                }
            }
        }
        Shape::Tuple(tys) => {
            let found = search.left(&of_all(&rows, tys.len()), &tys);
            left.extend(found.map(|parts| (Left::list("(", &parts, ")"), parts)));
        }
        _ => {
            let found = search.left(&rows, std::slice::from_ref(ty));
            left.extend(found.map(|value| (value[0].clone(), Vec::new())));
        }
    }
    if left.is_empty() || search.steps > STEPS {
        return None;
    }
    Some(Missing {
        example: left.iter().any(|(value, _)| value.example),
        values: left
            .into_iter()
            .map(|(value, parts)| Value {
                text: value.text,
                parts: parts.into_iter().map(|p| p.text).collect(),
            })
            .collect(),
    })
}

/// Past this many steps the arms are not judged: a `when` on a wide tuple of
/// choices can take a number of them that grows with every part.
const STEPS: usize = 200_000;

struct Search<'a, T> {
    shape: &'a mut dyn FnMut(&T) -> Shape<T>,
    steps: usize,
}

impl<T: Clone> Search<'_, T> {
    /// Values of the types `tys` that no row fits.
    fn left(&mut self, rows: &[Vec<Pat>], tys: &[T]) -> Option<Vec<Left>> {
        self.steps += 1;
        if self.steps > STEPS {
            return None;
        }
        let Some((ty, rest)) = tys.split_first() else {
            return rows.is_empty().then(Vec::new);
        };
        let rows = &split_or(rows);
        // No row looks at this value.
        if rows.iter().all(|r| r[0] == Pat::Any) {
            let left = self.left(&any_rows(rows, 0), rest)?;
            return Some(prepend(Left::any(), left));
        }
        match (self.shape)(ty) {
            Shape::Cases(cases) => cases.iter().enumerate().find_map(|(i, (name, parts))| {
                let (parts, rest) = self.left_with(&of_case(rows, i, parts.len()), parts, rest)?;
                Some(prepend(show_case(name, &parts), rest))
            }),
            Shape::Tuple(parts) => {
                let (parts, rest) = self.left_with(&of_all(rows, parts.len()), &parts, rest)?;
                Some(prepend(Left::list("(", &parts, ")"), rest))
            }
            Shape::Record(name, fields) => {
                let tys: Vec<T> = fields.iter().map(|(_, ty)| ty.clone()).collect();
                let (parts, rest) = self.left_with(&of_all(rows, tys.len()), &tys, rest)?;
                let named: Vec<Left> = fields
                    .iter()
                    .zip(&parts)
                    .filter(|(_, p)| p.text != "_")
                    .map(|((field, _), p)| Left {
                        text: format!("{field}: {}", p.text),
                        example: p.example,
                    })
                    .collect();
                Some(prepend(
                    Left::list(&format!("{name} {{ "), &named, " }"),
                    rest,
                ))
            }
            Shape::Array(elem, len) => {
                let tys = vec![elem; len];
                let (parts, rest) = self.left_with(&of_all(rows, len), &tys, rest)?;
                Some(prepend(Left::list("[", &parts, "]"), rest))
            }
            Shape::Numbers(low, high) => {
                let mut found = stretches(rows, low, high).into_iter().filter_map(|(a, b)| {
                    let fit: Vec<Vec<Pat>> = opened(rows, |p| match p {
                        Pat::Numbers(lo, hi) if *lo <= a && b <= *hi => Some(Vec::new()),
                        Pat::Any => Some(Vec::new()),
                        _ => None,
                    });
                    Some((a, b, self.left(&fit, rest)?))
                });
                let (a, b, left) = found.next()?;
                let shown = Left {
                    // The number nearest to zero.
                    text: 0.clamp(a, b).to_string(),
                    example: a < b || found.next().is_some(),
                };
                Some(prepend(shown, left))
            }
            Shape::Endless(examples) => {
                let left = self.left(&any_rows(rows, 0), rest)?;
                let free = examples
                    .iter()
                    .find(|e| !rows.iter().any(|r| matches!(&r[0], Pat::One(s) if s == *e)));
                let shown = Left {
                    text: free.map_or("_", |e| e).to_string(),
                    example: free.is_some(),
                };
                Some(prepend(shown, left))
            }
            Shape::List(elem) => {
                let longest = rows
                    .iter()
                    .map(|r| match &r[0] {
                        Pat::Items(items, _) => items.len(),
                        _ => 0,
                    })
                    .max()
                    .unwrap_or(0);
                // A list longer than any arm looks into is like any other.
                (0..=longest + 1).find_map(|len| {
                    let tys = vec![elem.clone(); len];
                    let (parts, rest) = self.left_with(&of_length(rows, len), &tys, rest)?;
                    let mut shown = Left::list("[", &parts, "]");
                    if len > longest {
                        shown.text = format!("[{}..]", "_, ".repeat(len));
                    }
                    Some(prepend(shown, rest))
                })
            }
            Shape::Unknown => {
                let left = self.left(&any_rows(rows, 0), rest)?;
                Some(prepend(Left::any(), left))
            }
        }
    }

    /// The same for the parts of one value and then the values beside it.
    fn left_with(
        &mut self,
        rows: &[Vec<Pat>],
        parts: &[T],
        rest: &[T],
    ) -> Option<(Vec<Left>, Vec<Left>)> {
        let tys: Vec<T> = parts.iter().chain(rest).cloned().collect();
        let mut left = self.left(rows, &tys)?;
        let rest = left.split_off(parts.len());
        Some((left, rest))
    }
}

fn prepend(first: Left, mut rest: Vec<Left>) -> Vec<Left> {
    rest.insert(0, first);
    rest
}

/// `name(parts)`, without parts that may be anything: `Op.Text`, `some(none)`.
fn show_case(name: &str, parts: &[Left]) -> Left {
    match parts.iter().all(|p| p.text == "_") {
        true if name == "some" || name == "ok" || name == "err" => Left::of(&format!("{name}(_)")),
        true => Left::of(name),
        false => Left::list(&format!("{name}("), parts, ")"),
    }
}

/// One row for each way an `a | b` in the first column can go.
fn split_or(rows: &[Vec<Pat>]) -> Vec<Vec<Pat>> {
    rows.iter()
        .flat_map(|row| match &row[0] {
            Pat::Or(any) => {
                let each: Vec<Vec<Pat>> = any
                    .iter()
                    .map(|p| {
                        let mut row = row.clone();
                        row[0] = p.clone();
                        row
                    })
                    .collect();
                split_or(&each)
            }
            _ => vec![row.clone()],
        })
        .collect()
}

/// The rows that `parts` finds a way into, each with the parts it asks for in
/// place of its first column.
fn opened(rows: &[Vec<Pat>], parts: impl Fn(&Pat) -> Option<Vec<Pat>>) -> Vec<Vec<Pat>> {
    split_or(rows)
        .iter()
        .filter_map(|row| {
            let mut out = parts(&row[0])?;
            out.extend_from_slice(&row[1..]);
            Some(out)
        })
        .collect()
}

fn any_rows(rows: &[Vec<Pat>], width: usize) -> Vec<Vec<Pat>> {
    opened(rows, |p| (*p == Pat::Any).then(|| vec![Pat::Any; width]))
}

fn of_case(rows: &[Vec<Pat>], case: usize, width: usize) -> Vec<Vec<Pat>> {
    opened(rows, |p| match p {
        Pat::Any => Some(vec![Pat::Any; width]),
        Pat::Case(c, parts) if *c == case => {
            // `Op.Bin` alone asks nothing of its parts.
            let mut parts = parts.clone();
            parts.resize(width, Pat::Any);
            Some(parts)
        }
        _ => None,
    })
}

fn of_all(rows: &[Vec<Pat>], width: usize) -> Vec<Vec<Pat>> {
    opened(rows, |p| match p {
        Pat::Any => Some(vec![Pat::Any; width]),
        Pat::All(parts) => Some(parts.clone()),
        Pat::Items(items, more) if items.len() == width || (*more && items.len() < width) => {
            let mut items = items.clone();
            items.resize(width, Pat::Any);
            Some(items)
        }
        _ => None,
    })
}

fn of_length(rows: &[Vec<Pat>], len: usize) -> Vec<Vec<Pat>> {
    of_all(rows, len)
}

/// `low..=high` in stretches whose numbers the rows do not tell apart, those
/// nearest to zero first.
fn stretches(rows: &[Vec<Pat>], low: i128, high: i128) -> Vec<(i128, i128)> {
    // Where a stretch starts.
    let mut starts = vec![low, 0.clamp(low, high)];
    for row in rows {
        if let Pat::Numbers(lo, hi) = row[0] {
            starts.push(lo);
            starts.push(hi + 1);
        }
    }
    starts.retain(|s| (low..=high).contains(s));
    starts.sort_unstable();
    starts.dedup();
    let mut out: Vec<(i128, i128)> = starts
        .iter()
        .enumerate()
        .map(|(i, s)| (*s, starts.get(i + 1).map_or(high, |next| next - 1)))
        .collect();
    out.sort_by_key(|(a, b)| 0.clamp(*a, *b).unsigned_abs());
    out
}

/// What is wrong with matching `pattern` against a value of type `ty`.
pub(super) fn cannot_match(pattern: &AstWhenPattern, ty: &str) -> String {
    use AstWhenPattern as P;
    let what = match pattern {
        P::OptionSome { .. } => "`some(..)`".to_string(),
        P::OptionNone => "`none`".to_string(),
        P::ResultOk { .. } => "`ok(..)`".to_string(),
        P::ResultErr { .. } => "`err(..)`".to_string(),
        P::EnumVariant {
            enum_name,
            variant_name,
            ..
        } => match enum_name.is_empty() {
            true => format!("the variant `{variant_name}`"),
            false => format!("`{}.{variant_name}`", enum_name.replace("__", ".")),
        },
        P::IntLit(n) => format!("the number `{n}`"),
        P::FloatLit(f) => format!("the number `{f:?}`"),
        P::Range { lo, hi } => format!("the range `{lo}..={hi}`"),
        P::FloatRange { lo, hi } => format!("the range `{lo:?}..={hi:?}`"),
        P::BoolLit(b) => format!("`{b}`"),
        P::StringLit(_) => "a text pattern".to_string(),
        P::Tuple(_) => "a tuple pattern".to_string(),
        P::Slice { .. } => "a list pattern".to_string(),
        P::Struct { struct_name, .. } => {
            format!("the record pattern `{}`", struct_name.replace("__", "."))
        }
        P::Wildcard | P::Or(_) | P::Binding { .. } => "this pattern".to_string(),
    };
    format!("{what} cannot match `{ty}`")
}

/// For a pattern of `parts` parts and a value of type `ty`, which has `has`.
pub(super) fn wrong_count(parts: usize, ty: &str, has: usize) -> String {
    let s = if parts == 1 { "" } else { "s" };
    format!("this pattern has {parts} part{s}, but `{ty}` has {has}")
}

/// For `val (a, b) = value` with `names` names. `ty` is the type of the value,
/// and `has` the number of its parts if it can be taken apart.
pub(super) fn wrong_names(names: usize, ty: &str, has: Option<usize>) -> Diagnostic {
    let Some(has) = has else {
        let what = format!("only a tuple or a record can be taken apart, but this is `{ty}`");
        return Diagnostic::error(what).with_code("E0124");
    };
    let s = |n: usize| if n == 1 { "" } else { "s" };
    let what = format!(
        "`{ty}` has {has} part{}, but {names} name{} given for {}",
        s(has),
        if names == 1 { " is" } else { "s are" },
        if has == 1 { "it" } else { "them" },
    );
    let d = Diagnostic::error(what).with_code("E0125");
    match names < has {
        true => d.with_help("write `_` for each part that is not needed"),
        false => d,
    }
}

pub(super) fn wrong_payload(variant: &str, has: usize, binds: usize) -> String {
    let s = if has == 1 { "" } else { "s" };
    format!("`{variant}` has {has} field{s}, but the pattern binds {binds}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `i`: a number, `b`: a truth value, `o`: an option of numbers,
    /// `t`: a tuple of two options, `l`: a list of numbers, `s`: a text.
    fn shape(ty: &char) -> Shape<char> {
        let none = Vec::new;
        match ty {
            'i' => Shape::Numbers(MIN, MAX),
            'u' => Shape::Numbers(0, 255),
            'b' => Shape::Cases(vec![("false".into(), none()), ("true".into(), none())]),
            'o' => Shape::Cases(vec![("some".into(), vec!['i']), ("none".into(), none())]),
            't' => Shape::Tuple(vec!['o', 'o']),
            'l' => Shape::List('i'),
            _ => Shape::Endless(&["\"\"", "\"a\""]),
        }
    }

    /// The values left out, `..` after some of them.
    fn left(rows: Vec<Pat>, ty: char) -> Option<String> {
        let left = missing(rows, &ty, &mut shape)?;
        let shown: Vec<&str> = left.values.iter().map(|v| v.text.as_str()).collect();
        Some(format!(
            "{}{}",
            shown.join(" "),
            if left.example { " .." } else { "" }
        ))
    }

    fn some(p: Pat) -> Pat {
        Pat::Case(0, vec![p])
    }

    const MIN: i128 = i64::MIN as i128;
    const MAX: i128 = i64::MAX as i128;

    fn none() -> Pat {
        Pat::Case(1, vec![])
    }

    #[test]
    fn every_case_left_out_is_named() {
        assert_eq!(left(vec![], 'b').as_deref(), Some("false true"));
        assert_eq!(left(vec![some(Pat::Any)], 'o').as_deref(), Some("none"));
        assert_eq!(left(vec![some(Pat::Any), none()], 'o'), None);
        assert_eq!(left(vec![Pat::Any], 'o'), None);
    }

    #[test]
    fn a_part_that_is_tested_leaves_the_rest() {
        // The example is the uncovered number nearest zero. The option
        // carries a signed integer, so -1 is closer than 10.
        let rows = vec![some(Pat::Numbers(0, 9)), none()];
        assert_eq!(left(rows, 'o').as_deref(), Some("some(-1) .."));
        let rows = vec![some(Pat::Numbers(MIN, 9)), none()];
        assert_eq!(left(rows, 'o').as_deref(), Some("some(10) .."));
        assert_eq!(
            left(vec![Pat::Numbers(0, 9)], 'u').as_deref(),
            Some("10 ..")
        );
    }

    #[test]
    fn numbers_are_covered_by_ranges_that_meet() {
        let halves = vec![Pat::Numbers(MIN, -1), Pat::Numbers(0, MAX)];
        assert_eq!(left(halves, 'i'), None);
        assert_eq!(
            left(vec![Pat::Numbers(0, 200), Pat::Numbers(201, 255)], 'u'),
            None
        );
        // One number short: that one is named.
        let rows = vec![Pat::Numbers(0, 200), Pat::Numbers(202, 255)];
        assert_eq!(left(rows, 'u').as_deref(), Some("201"));
    }

    #[test]
    fn a_tuple_is_covered_together() {
        let row = |a: Pat, b: Pat| Pat::All(vec![a, b]);
        let three = vec![
            row(some(Pat::Any), some(Pat::Any)),
            row(some(Pat::Any), none()),
            row(none(), some(Pat::Any)),
        ];
        assert_eq!(left(three.clone(), 't').as_deref(), Some("(none, none)"));
        let all = [three, vec![row(Pat::Any, none())]].concat();
        assert_eq!(left(all, 't'), None);
        let either = vec![row(Pat::Or(vec![some(Pat::Any), none()]), Pat::Any)];
        assert_eq!(left(either, 't'), None);
    }

    #[test]
    fn a_list_is_covered_by_length() {
        let empty = Pat::Items(vec![], false);
        let one = Pat::Items(vec![Pat::Any], false);
        let more = Pat::Items(vec![Pat::Any], true);
        assert_eq!(left(vec![empty.clone(), more], 'l'), None);
        assert_eq!(
            left(vec![empty, one.clone()], 'l').as_deref(),
            Some("[_, _, ..]")
        );
        assert_eq!(left(vec![one], 'l').as_deref(), Some("[]"));
    }

    #[test]
    fn texts_never_run_out() {
        let rows = vec![Pat::One("\"\"".into())];
        assert_eq!(left(rows, 's').as_deref(), Some("\"a\" .."));
        assert_eq!(left(vec![Pat::Any], 's'), None);
    }
}
