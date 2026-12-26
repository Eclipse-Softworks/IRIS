//! Letter case and white space of `str`, as the C runtime has them.
//!
//! Both read `src/runtime/iris_case.inc`, so that a letter newer than the
//! Rust or C library of a machine is treated the same by both backends.

use std::collections::HashMap;
use std::sync::LazyLock;

const TABLE: &str = include_str!("../runtime/iris_case.inc");

/// What each character beyond ASCII becomes, where it changes.
struct Case {
    upper: HashMap<char, String>,
    lower: HashMap<char, String>,
}

static CASE: LazyLock<Case> = LazyLock::new(|| {
    let mut case = Case {
        upper: HashMap::new(),
        lower: HashMap::new(),
    };
    for row in TABLE.lines() {
        let Some((name, rest)) = row.strip_suffix(')').and_then(|r| r.split_once('(')) else {
            continue;
        };
        let numbers: Vec<i64> = rest
            .split(", ")
            .filter_map(|n| match n.strip_prefix("0x") {
                Some(hex) => i64::from_str_radix(hex, 16).ok(),
                None => n.parse().ok(),
            })
            .collect();
        let letter = |code: i64| u32::try_from(code).ok().and_then(char::from_u32);
        let table = if name.starts_with("IRIS_UPPER") {
            &mut case.upper
        } else {
            &mut case.lower
        };
        match (name.ends_with("_LONG"), numbers.as_slice()) {
            (true, [from, to @ ..]) => {
                let to = to.iter().filter(|code| **code != 0).copied();
                if let Some(from) = letter(*from) {
                    table.insert(from, to.filter_map(letter).collect());
                }
            }
            (false, &[first, last, step, difference]) => {
                for code in (first..=last).step_by(step.max(1) as usize) {
                    if let (Some(from), Some(to)) = (letter(code), letter(code + difference)) {
                        table.insert(from, to.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    case
});

/// Whether `c` has an upper or lower case.
fn is_cased(c: char) -> bool {
    c.is_ascii_alphabetic() || CASE.upper.contains_key(&c) || CASE.lower.contains_key(&c)
}

pub(super) fn to_upper(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match CASE.upper.get(&c) {
            Some(to) if !c.is_ascii() => out.push_str(to),
            _ => out.push(c.to_ascii_uppercase()),
        }
    }
    out
}

pub(super) fn to_lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut before = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == 'Σ' && before.is_some_and(is_cased) && !chars.peek().copied().is_some_and(is_cased)
        {
            // The last letter of a Greek word has a form of its own.
            out.push('ς');
        } else {
            match CASE.lower.get(&c) {
                Some(to) if !c.is_ascii() => out.push_str(to),
                _ => out.push(c.to_ascii_lowercase()),
            }
        }
        before = Some(c);
    }
    out
}

/// White space as Unicode defines it: the ASCII characters, U+0085, U+00A0
/// and the spaces and line breaks after them.
pub(super) fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t'..='\r'
            | ' '
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

pub(super) fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_change_case_as_rust_changes_them() {
        for text in ["héllo ß", "ŉ ΐ ﬃ", "ÀÉÎ Ω Ж ǅ", "ΟΔΥΣΣΕΥΣ, ΣΑΣ", "x²İ"]
        {
            assert_eq!(to_upper(text), text.to_uppercase());
            assert_eq!(to_lower(text), text.to_lowercase());
        }
    }

    #[test]
    fn white_space_is_rusts() {
        for c in '\0'..=char::MAX {
            assert_eq!(is_space(c), c.is_whitespace(), "{c:?}");
        }
    }
}
