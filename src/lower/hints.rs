//! Suggestions for diagnostics: the name the programmer probably meant, names
//! carried over from other languages, the module that exports a function, and
//! a placeholder value of a type.

/// Edit distance counting a swap of adjacent characters as one edit (optimal
/// string alignment), so `pritnln` is one edit from `println`.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate().take(m + 1) {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[n][m]
}

/// The closest candidate, if it is close enough to be a typo: one edit for
/// names of up to five characters, two beyond. One- and two-letter names get
/// no suggestion: `z` is one edit from every other one-letter name.
pub(crate) fn closest<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let len = name.chars().count();
    let allowed = match len {
        0..=2 => return None,
        3..=5 => 1,
        _ => 2,
    };
    let lower = name.to_ascii_lowercase();
    let mut best: Option<(usize, &str)> = None;
    for c in candidates {
        if c == name || c.starts_with("__") || c.contains("__") {
            continue;
        }
        // A difference of case alone is the most likely mistake of all.
        let d = if c.to_ascii_lowercase() == lower {
            0
        } else {
            edit_distance(name, c)
        };
        if d <= allowed
            && best
                .map(|(bd, bc)| d < bd || (d == bd && c < bc))
                .unwrap_or(true)
        {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c.to_string())
}

/// A name from another language and its IRIS spelling, with why. `called`:
/// the name is called, so function names from other languages apply too
/// (`count` is a fine variable but `count(xs)` means `len(xs)`).
pub(crate) fn foreign_name(name: &str, called: bool) -> Option<(&'static str, &'static str)> {
    if called {
        if let Some(found) = foreign_function(name) {
            return Some(found);
        }
    }
    Some(match name {
        "True" | "TRUE" => ("true", "booleans are written in lower case"),
        "False" | "FALSE" => ("false", "booleans are written in lower case"),
        "null" | "nil" | "None" | "NULL" | "undefined" | "nullptr" => (
            "none",
            "IRIS has no null: an absent value is `none`, an `option<T>`",
        ),
        _ => return None,
    })
}

/// The type a call such as `to_i64(x)` or `float(x)` would convert to.
pub(crate) fn conversion(name: &str) -> Option<&'static str> {
    Some(match name {
        "to_i64" | "to_int" | "int" | "i64" => "i64",
        "to_i32" | "i32" => "i32",
        "to_i8" | "i8" => "i8",
        "to_u8" | "u8" => "u8",
        "to_u32" | "u32" => "u32",
        "to_u64" | "u64" => "u64",
        "to_usize" | "usize" => "usize",
        "to_f32" | "f32" => "f32",
        "to_float" | "float" | "double" | "f64" => "f64",
        "to_bool" | "bool" => "bool",
        _ => return None,
    })
}

fn foreign_function(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "printf" | "puts" | "console" | "echo" | "print_line" => {
            ("println", "IRIS prints a line with `println`")
        }
        "length" | "size" | "count" | "strlen" => {
            ("len", "the length of a string or list is `len(x)`")
        }
        "append" | "push_back" => ("push", "a list grows with `push(xs, value)`"),
        "string" | "str" | "String" | "toString" | "to_string" => {
            ("to_str", "convert to text with `to_str(x)`")
        }
        _ => return None,
    })
}

/// The built-in type a name from another language means.
pub(crate) fn type_alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "int" | "integer" | "Int" | "Integer" | "long" | "Long" | "isize" | "i128" => "i64",
        "uint" | "UInt" | "u128" => "u64",
        "i16" | "short" => "i32",
        "u16" => "u32",
        "byte" => "u8",
        "float" | "double" | "Float" | "Double" | "number" | "Number" | "real" => "f64",
        "string" | "String" | "Str" | "char" | "Char" | "text" => "str",
        "boolean" | "Boolean" | "Bool" => "bool",
        "void" | "Void" | "None" | "()" | "Unit" => "unit",
        "List" | "Vec" | "vec" | "array" | "Array" => "list",
        "Map" | "HashMap" | "dict" | "Dict" | "hashmap" => "map",
        "Option" | "Optional" | "Maybe" => "option",
        "Result" => "result",
        _ => return None,
    })
}

/// Built-in type names, for suggesting the one meant by a misspelling.
pub(crate) const BUILTIN_TYPES: &[&str] = &[
    "i8", "i32", "i64", "u8", "u32", "u64", "usize", "f32", "f64", "bool", "str", "unit", "list",
    "map", "option", "result", "chan", "task", "tensor", "array",
];

/// The standard-library module that exports `pub def name`, if one does.
pub(crate) fn module_exporting(name: &str) -> Option<&'static str> {
    let needle = format!("pub def {name}(");
    let generic = format!("pub def {name}[");
    crate::stdlib::STDLIB_MODULE_NAMES
        .iter()
        .copied()
        .find(|module| {
            crate::stdlib::stdlib_source(module)
                .is_some_and(|src| src.contains(&needle) || src.contains(&generic))
        })
}

/// A value of `ty`, written in source, for filling in a missing field.
pub(crate) fn placeholder(ty: &crate::ir::types::IrType) -> Option<String> {
    use crate::ir::types::{DType, IrType};
    Some(match ty {
        IrType::Scalar(DType::F32) | IrType::Scalar(DType::F64) => "0.0".into(),
        IrType::Scalar(DType::Bool) => "false".into(),
        IrType::Scalar(_) => "0".into(),
        IrType::Str => "\"\"".into(),
        IrType::List(_) => "list()".into(),
        IrType::Map(_, _) => "map()".into(),
        IrType::Option(_) => "none".into(),
        _ => return None,
    })
}

/// The broad kind of a type, for deciding whether an argument can be the
/// parameter's type. `None` when the type is not known well enough to judge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Int,
    Float,
    Bool,
    Str,
    List,
    Map,
    Option,
    Result,
    Named(String),
}

pub(crate) fn kind(ty: &crate::ir::types::IrType) -> Option<Kind> {
    use crate::ir::types::{DType, IrType};
    Some(match ty {
        IrType::Scalar(DType::F32 | DType::F64) => Kind::Float,
        IrType::Scalar(DType::Bool) => Kind::Bool,
        IrType::Scalar(_) => Kind::Int,
        IrType::Str => Kind::Str,
        IrType::List(_) => Kind::List,
        IrType::Map(_, _) => Kind::Map,
        IrType::Option(_) => Kind::Option,
        IrType::ResultType(_, _) => Kind::Result,
        // Monomorphised names (`Box__i64`) are compared elsewhere.
        IrType::Struct { name, .. } | IrType::Enum { name, .. } if !name.contains("__") => {
            Kind::Named(name.clone())
        }
        _ => return None,
    })
}

/// Whether an argument of type `arg` clearly cannot be passed for a parameter
/// of type `param`. Only certain mismatches count: an integer passed for a
/// float is converted, and anything not fully known is left to type inference.
pub(crate) fn incompatible(
    arg: &crate::ir::types::IrType,
    param: &crate::ir::types::IrType,
) -> bool {
    match (kind(arg), kind(param)) {
        (Some(Kind::Int), Some(Kind::Float)) => false,
        (Some(a), Some(p)) => a != p,
        _ => false,
    }
}

/// How a type is written in source, for messages: `list<Box<i64>>`, `Shape`
/// and `dyn Named`, whatever the compiler calls them.
pub(crate) fn type_name(ty: &crate::ir::types::IrType) -> String {
    written(ty, &super::is_generic_record, false)
}

/// `ty` as a program would declare it, for use after lowering: `generic`
/// holds the names of the generic records and choices. A type that cannot be
/// written (a private one of another file) gives text that does not name it.
pub(crate) fn source_type(
    ty: &crate::ir::types::IrType,
    generic: &std::collections::HashSet<String>,
) -> String {
    written(ty, &|base| generic.contains(base), true)
}

fn written(
    ty: &crate::ir::types::IrType,
    is_generic: &dyn Fn(&str) -> bool,
    source: bool,
) -> String {
    use crate::ir::types::IrType as T;
    let type_name = |ty: &T| written(ty, is_generic, source);
    let all = |types: &[T]| types.iter().map(type_name).collect::<Vec<_>>().join(", ");
    match ty {
        T::Struct { name, .. } | T::Enum { name, .. } => named(name, is_generic, source),
        T::TraitObject { name, .. } => format!("dyn {}", own_name(name)),
        T::Tuple(parts) => format!("({})", all(parts)),
        T::Fn { params, ret } if source => format!("|{}| -> {}", all(params), type_name(ret)),
        T::Fn { params, ret } => format!("({}) -> {}", all(params), type_name(ret)),
        T::Array { elem, len } => format!("[{}; {len}]", type_name(elem)),
        T::Slice { elem, is_mut: true } => format!("&mut [{}]", type_name(elem)),
        T::Slice { elem, .. } => format!("&[{}]", type_name(elem)),
        T::MutRef(inner) => format!("&mut {}", type_name(inner)),
        T::Option(inner) => format!("option<{}>", type_name(inner)),
        T::ResultType(ok, err) => format!("result<{}, {}>", type_name(ok), type_name(err)),
        T::List(elem) => format!("list<{}>", type_name(elem)),
        T::Map(key, value) => format!("map<{}, {}>", type_name(key), type_name(value)),
        T::Chan(elem) => format!("chan<{}>", type_name(elem)),
        T::Task(elem) => format!("task<{}>", type_name(elem)),
        T::Atomic(inner) => format!("atomic<{}>", type_name(inner)),
        T::Mutex(inner) => format!("mutex<{}>", type_name(inner)),
        T::Grad(inner) => format!("grad<{}>", type_name(inner)),
        T::Sparse(inner) => format!("sparse<{}>", type_name(inner)),
        T::WeakRef(inner) => format!("weak_ref<{}>", type_name(inner)),
        other => other.to_string(),
    }
}

/// `Kind` for `shapes__Kind`.
pub(crate) fn own_name(full: &str) -> &str {
    full.rsplit("__").next().unwrap_or(full)
}

/// `Box` for `shapes__Box__i64` and for `shapes__Box`.
pub(crate) fn record_name(full: &str) -> String {
    let mut shown = named_type(full);
    if let Some(arguments) = shown.find('<') {
        shown.truncate(arguments);
    }
    shown
}

/// `Box<i64>` for the record `shapes__Box__i64`, where `shapes__Box` is
/// generic; `Kind` for `shapes__Kind`.
pub(crate) fn named_type(full: &str) -> String {
    named(full, &super::is_generic_record, false)
}

fn named(full: &str, is_generic: &dyn Fn(&str) -> bool, source: bool) -> String {
    let generic = full
        .match_indices("__")
        .map(|(i, _)| (&full[..i], &full[i + 2..]))
        .find(|(base, _)| is_generic(base));
    let Some((base, mut rest)) = generic else {
        return own_name(full).to_owned();
    };
    let mut args = Vec::new();
    while !rest.is_empty() {
        // A brought type's name has the separator in it too.
        let file = super::declaring_module(rest).map_or(0, |file| file.len() + 2);
        let end = rest[file..].find("__").map_or(rest.len(), |i| file + i);
        let argument = super::types::parse_mangled_type(&rest[..end]).0;
        args.push(written(&argument, is_generic, source));
        rest = rest[end..].trim_start_matches('_');
    }
    format!("{}<{}>", own_name(base), args.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transposition_is_one_edit() {
        assert_eq!(edit_distance("pritnln", "println"), 1);
        assert_eq!(edit_distance("totl", "total"), 1);
        assert_eq!(edit_distance("abc", "abc"), 0);
    }

    #[test]
    fn short_names_get_no_suggestion() {
        assert_eq!(closest("z", ["x", "y"]), None);
        assert_eq!(closest("ab", ["ac"]), None);
        assert_eq!(closest("totl", ["total", "x"]), Some("total".into()));
        assert_eq!(
            closest("pritnln", ["println", "print"]),
            Some("println".into())
        );
        assert_eq!(closest("Total", ["total"]), Some("total".into()));
    }

    #[test]
    fn a_stdlib_export_is_found() {
        assert!(module_exporting("sqrt_f64")
            .or(module_exporting("clamp"))
            .is_some());
        assert_eq!(module_exporting("definitely_not_a_function_xyz"), None);
    }
}
