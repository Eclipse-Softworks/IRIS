//! Functions that write program state as text and read it back, for a program
//! that may be replaced while it runs (`iris evolve`).
//!
//! The next version of a program starts from the state of the one before it.
//! The host copies numbers, text, lists of those and plain records itself. For
//! every other type -- a map, a list of records, an option, a choice -- the
//! compiler adds two functions for the variable, written in IRIS, so that the
//! language's own rules make the new value on both backends:
//!
//! ```iris
//! def __iris_state_out__seen(unused: str) -> str
//! def __iris_state_in__seen(text: str) -> str
//! ```
//!
//! The text has one word on a line: a number, `true`, the length of a list and
//! then its elements, the position of a variant and then what it holds. A
//! function, a `dyn` value, a channel, a task, a tensor and a record with a
//! `drop` have no such form, and a variable that holds one starts afresh.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::{rewrite_uses, Names};
use crate::meta::ast_type_name;
use crate::parser::ast::{AstGenericParam, AstModule, AstScalarKind, AstType};
use crate::parser::lexer::Lexer;
use crate::parser::parse::Parser;

/// How the names of the two functions of a variable begin.
pub(crate) const WRITER: &str = "__iris_state_out__";
pub(crate) const READER: &str = "__iris_state_in__";

/// Longer fixed arrays are not worth the code that builds one.
const LONGEST_ARRAY: usize = 256;

/// The built-ins that the functions call. A program with a function of one of
/// these names gets none.
const CALLED: &[&str] = &[
    "atomic",
    "atomic_load",
    "is_ok",
    "is_some",
    "join",
    "list",
    "list_get",
    "list_len",
    "list_push",
    "map",
    "map_entries",
    "map_set",
    "mutex_lock",
    "mutex_new",
    "mutex_unlock",
    "panic",
    "parse_f64",
    "parse_i64",
    "split",
    "str_replace",
    "to_f64",
    "to_str",
    "unwrap",
    "unwrap_err",
];

const HELPERS: &str = r#"
def __iris_state_word(words: list<str>, at: &mut i64) -> str {
    val word = list_get(words, *at)
    *at = *at + 1
    return word
}
def __iris_state_number(words: list<str>, at: &mut i64) -> i64 {
    return unwrap(parse_i64(__iris_state_word(words, at)))
}
def __iris_state_float_out(v: f64) -> str {
    if v != v { return "nan" }
    if v - v != 0.0 { return if v > 0.0 { "inf" } else { "-inf" } }
    return to_str(v)
}
def __iris_state_float_in(word: str) -> f64 {
    val zero = 0.0
    if word == "nan" { return zero / zero }
    if word == "inf" { return 1.0 / zero }
    if word == "-inf" { return -1.0 / zero }
    return unwrap(parse_f64(word))
}
"#;

/// Adds the functions for each variable of `ast` that needs them.
pub(crate) fn add(ast: &mut AstModule) {
    let mut taken = ast.functions.iter().map(|f| f.name.name.as_str());
    if ast.state_vars.is_empty() || taken.any(|name| CALLED.contains(&name)) {
        return;
    }
    let mut codec = Codec {
        ast,
        brings: crate::lower::bring_prefixes(&ast.brings),
        text: String::from(HELPERS),
        made: HashMap::new(),
        aliases: HashMap::new(),
    };
    let mut any = false;
    for var in &ast.state_vars {
        let Some(ty) = codec.named_in_full(&var.ty) else {
            continue;
        };
        if codec.host_copies(&ty) || !codec.has_a_form(&ty, &mut HashSet::new()) {
            continue;
        }
        any = true;
        let k = codec.functions_for(&ty);
        let name = &var.name.name;
        let _ = write!(
            codec.text,
            r#"
def {WRITER}{name}(unused: str) -> str {{
    val out: list<str> = list()
    __iris_state_put_{k}(out, {name})
    return join(out, "\n")
}}
def {READER}{name}(text: str) -> str {{
    val words = split(text, "\n")
    var at = 0
    val v = __iris_state_get_{k}(words, &mut at)
    if at != list_len(words) {{ return "the text goes on after the value" }}
    {name} = v
    return ""
}}
"#
        );
    }
    if !any {
        return;
    }
    let Codec { text, aliases, .. } = codec;
    let base = crate::note_generated_source("<stdlib>/state.iris", &text);
    let Ok(mut tokens) = Lexer::new(&text).tokenize() else {
        debug_assert!(false, "the generated text has no strange characters");
        return;
    };
    for token in &mut tokens {
        token.span.start.0 += base;
        token.span.end.0 += base;
    }
    let (mut made, errors) = Parser::new(&tokens).parse_module_recovering();
    debug_assert!(errors.is_empty(), "{errors:?}\n{text}");
    if !errors.is_empty() {
        return;
    }
    // A name such as `lib__Rec` cannot be written before a `{`.
    let names = Names {
        full: aliases
            .into_iter()
            .map(|(full, short)| (short, full))
            .collect(),
        ..Names::default()
    };
    rewrite_uses(&mut made, &names);
    ast.functions.append(&mut made.functions);
}

struct Codec<'a> {
    ast: &'a AstModule,
    brings: Vec<String>,
    text: String,
    /// The number in the names of a type's functions, by the type's text.
    made: HashMap<String, usize>,
    /// The short names that stand for records and choices in the text.
    aliases: HashMap<String, String>,
}

impl Codec<'_> {
    /// `ty` with the full names of its records and choices; `None` for one
    /// that is not found.
    fn named_in_full(&self, ty: &AstType) -> Option<AstType> {
        let all = |tys: &[AstType]| -> Option<Vec<AstType>> {
            tys.iter().map(|t| self.named_in_full(t)).collect()
        };
        let boxed = |t: &AstType| self.named_in_full(t).map(Box::new);
        Some(match ty {
            AstType::Scalar(..) => ty.clone(),
            AstType::Named(name, _) if name == "str" => ty.clone(),
            AstType::Named(name, at) => AstType::Named(self.full_name(name)?, *at),
            AstType::Generic { name, args, span } => AstType::Generic {
                name: self.full_name(name)?,
                args: all(args)?,
                span: *span,
            },
            AstType::List(t, at) => AstType::List(boxed(t)?, *at),
            AstType::Option(t, at) => AstType::Option(boxed(t)?, *at),
            AstType::Atomic(t, at) => AstType::Atomic(boxed(t)?, *at),
            AstType::Mutex(t, at) => AstType::Mutex(boxed(t)?, *at),
            AstType::Map(k, v, at) => AstType::Map(boxed(k)?, boxed(v)?, *at),
            AstType::Result(t, e, at) => AstType::Result(boxed(t)?, boxed(e)?, *at),
            AstType::Tuple(parts, at) => AstType::Tuple(all(parts)?, *at),
            AstType::Array {
                elem,
                len,
                len_expr,
                span,
            } => AstType::Array {
                elem: boxed(elem)?,
                len: *len,
                len_expr: len_expr.clone(),
                span: *span,
            },
            _ => return None,
        })
    }

    /// As lowering finds it: the program's own type, then those of the files
    /// it brings.
    fn full_name(&self, name: &str) -> Option<String> {
        let known = |full: &str| {
            self.ast.structs.iter().any(|s| s.name.name == full)
                || self.ast.enums.iter().any(|e| e.name.name == full)
        };
        if known(name) {
            return Some(name.to_owned());
        }
        let mut brought = self.brings.iter().map(|file| format!("{file}__{name}"));
        brought.find(|full| known(full))
    }

    /// Whether the host copies such a value itself
    /// (`llvm_orc::state_type_carried`).
    fn host_copies(&self, ty: &AstType) -> bool {
        let plain = |t: &AstType| match t {
            AstType::Scalar(kind, _) => matches!(
                kind,
                AstScalarKind::I64 | AstScalarKind::F64 | AstScalarKind::Bool
            ),
            _ => false,
        };
        let text = |t: &AstType| matches!(t, AstType::Named(n, _) if n == "str");
        match ty {
            AstType::List(elem, _) => plain(elem) || text(elem),
            AstType::Named(name, _) if !text(ty) => {
                let record = self.ast.structs.iter().find(|s| s.name.name == *name);
                record
                    .is_some_and(|r| !r.fields.is_empty() && r.fields.iter().all(|f| plain(&f.ty)))
            }
            _ => plain(ty) || text(ty),
        }
    }

    fn has_drop(&self, name: &str) -> bool {
        self.ast
            .impls
            .iter()
            .any(|i| i.trait_name == "Drop" && i.type_name == name)
    }

    /// Whether every part of a `ty` can be written as text.
    fn has_a_form(&self, ty: &AstType, asked: &mut HashSet<String>) -> bool {
        let mut each = |tys: &[&AstType]| tys.iter().all(|t| self.has_a_form(t, asked));
        match ty {
            AstType::Scalar(..) => true,
            AstType::Named(name, _) if name == "str" => true,
            AstType::List(t, _)
            | AstType::Option(t, _)
            | AstType::Atomic(t, _)
            | AstType::Mutex(t, _) => each(&[t]),
            AstType::Map(a, b, _) | AstType::Result(a, b, _) => each(&[a, b]),
            AstType::Tuple(parts, _) => each(&parts.iter().collect::<Vec<_>>()),
            AstType::Array { elem, .. } => array_len(ty).is_some() && each(&[elem]),
            AstType::Named(name, _) | AstType::Generic { name, .. } => {
                if self.has_drop(name) {
                    return false;
                }
                if !asked.insert(ast_type_name(ty)) {
                    return true;
                }
                let Some(parts) = self.parts(ty) else {
                    return false;
                };
                let parts: Option<Vec<AstType>> =
                    parts.iter().map(|t| self.named_in_full(t)).collect();
                parts.is_some_and(|parts| parts.iter().all(|t| self.has_a_form(t, asked)))
            }
            _ => false,
        }
    }

    /// The types of the fields of a record, or of all that a choice holds.
    fn parts(&self, ty: &AstType) -> Option<Vec<AstType>> {
        let (name, args): (&String, &[AstType]) = match ty {
            AstType::Named(name, _) => (name, &[]),
            AstType::Generic { name, args, .. } => (name, args),
            _ => return None,
        };
        if let Some(record) = self.ast.structs.iter().find(|s| s.name.name == *name) {
            let mut subs = HashMap::new();
            for (i, param) in record.type_params.iter().enumerate() {
                let AstGenericParam::Type(param, ..) = param else {
                    return None;
                };
                subs.insert(param.clone(), args.get(i)?.clone());
            }
            let given = |t: &AstType| crate::lower::substitute_ast_type(t, &subs, &HashMap::new());
            return Some(record.fields.iter().map(|f| given(&f.ty)).collect());
        }
        let choice = self.ast.enums.iter().find(|e| e.name.name == *name)?;
        Some(
            choice
                .variants
                .iter()
                .flat_map(|v| v.fields.clone())
                .collect(),
        )
    }

    /// `ty` as it is written in the text.
    fn text_of(&mut self, ty: &AstType) -> String {
        match ty {
            AstType::Named(name, _) if name != "str" => self.alias(name),
            AstType::Generic { name, args, .. } => {
                let args: Vec<String> = args.iter().map(|t| self.text_of(t)).collect();
                format!("{}<{}>", self.alias(name), args.join(", "))
            }
            AstType::List(t, _) => format!("list<{}>", self.text_of(t)),
            AstType::Option(t, _) => format!("option<{}>", self.text_of(t)),
            AstType::Atomic(t, _) => format!("atomic<{}>", self.text_of(t)),
            AstType::Mutex(t, _) => format!("mutex<{}>", self.text_of(t)),
            AstType::Map(k, v, _) => format!("map<{}, {}>", self.text_of(k), self.text_of(v)),
            AstType::Result(t, e, _) => {
                format!("result<{}, {}>", self.text_of(t), self.text_of(e))
            }
            AstType::Tuple(parts, _) => {
                let parts: Vec<String> = parts.iter().map(|t| self.text_of(t)).collect();
                format!("({})", parts.join(", "))
            }
            AstType::Array { elem, .. } => {
                format!("[{}; {}]", self.text_of(elem), array_len(ty).unwrap_or(0))
            }
            _ => ast_type_name(ty),
        }
    }

    fn alias(&mut self, full: &str) -> String {
        let next = self.aliases.len();
        let alias = self.aliases.entry(full.to_owned());
        alias.or_insert_with(|| format!("IrisState{next}")).clone()
    }

    /// Writes the two functions for `ty`, if they are not there, and gives
    /// their number.
    fn functions_for(&mut self, ty: &AstType) -> usize {
        let shown = self.text_of(ty);
        if let Some(&k) = self.made.get(&shown) {
            return k;
        }
        let k = self.made.len();
        self.made.insert(shown.clone(), k);
        let (put, get) = self.bodies(ty, &shown);
        let _ = write!(
            self.text,
            "def __iris_state_put_{k}(out: list<str>, v: {shown}) {{\n{put}}}\n\
             def __iris_state_get_{k}(words: list<str>, at: &mut i64) -> {shown} {{\n{get}}}\n"
        );
        k
    }

    fn bodies(&mut self, ty: &AstType, shown: &str) -> (String, String) {
        let word = "__iris_state_word(words, at)";
        let number = "__iris_state_number(words, at)";
        let float = "__iris_state_float";
        let one = |put: &str, get: &str| {
            (
                format!("    list_push(out, {put})\n"),
                format!("    return {get}\n"),
            )
        };
        match ty {
            AstType::Scalar(kind, _) => match kind {
                AstScalarKind::F64 => one(
                    &format!("{float}_out(v)"),
                    &format!("{float}_in({word})"),
                ),
                AstScalarKind::F32 => one(
                    &format!("{float}_out(to_f64(v))"),
                    &format!("{float}_in({word}) to f32"),
                ),
                AstScalarKind::Bool => one("to_str(v)", &format!("{word} == \"true\"")),
                AstScalarKind::I64 => one("to_str(v)", number),
                // Two halves: an `i64` cannot hold every one of these.
                AstScalarKind::U64 | AstScalarKind::USize => (
                    "    list_push(out, to_str((v / 4294967296) to i64))\n    \
                     list_push(out, to_str((v % 4294967296) to i64))\n"
                        .to_owned(),
                    format!(
                        "    val high = {number} to {shown}\n    val low = {number} to {shown}\n    \
                         return high * 4294967296 + low\n"
                    ),
                ),
                _ => one("to_str(v to i64)", &format!("{number} to {shown}")),
            },
            // A line break ends a word.
            AstType::Named(name, _) if name == "str" => one(
                r#"str_replace(str_replace(v, "\\", "\\s"), "\n", "\\n")"#,
                &format!(r#"str_replace(str_replace({word}, "\\n", "\n"), "\\s", "\\")"#),
            ),
            AstType::List(t, _) => {
                let e = self.functions_for(t);
                (
                    format!(
                        "    list_push(out, to_str(list_len(v)))\n    \
                         for i in 0..list_len(v) {{ __iris_state_put_{e}(out, list_get(v, i)) }}\n"
                    ),
                    format!(
                        "    val r: {shown} = list()\n    val n = {number}\n    \
                         for i in 0..n {{ list_push(r, __iris_state_get_{e}(words, at)) }}\n    \
                         return r\n"
                    ),
                )
            }
            AstType::Map(a, b, _) => {
                let (a, b) = (self.functions_for(a), self.functions_for(b));
                (
                    format!(
                        "    val all = map_entries(v)\n    list_push(out, to_str(list_len(all)))\n    \
                         for i in 0..list_len(all) {{\n        val entry = list_get(all, i)\n        \
                         __iris_state_put_{a}(out, entry.0)\n        \
                         __iris_state_put_{b}(out, entry.1)\n    }}\n"
                    ),
                    format!(
                        "    val r: {shown} = map()\n    val n = {number}\n    for i in 0..n {{\n        \
                         val key = __iris_state_get_{a}(words, at)\n        \
                         val held = __iris_state_get_{b}(words, at)\n        \
                         map_set(r, key, held)\n    }}\n    return r\n"
                    ),
                )
            }
            AstType::Option(t, _) => {
                let e = self.functions_for(t);
                (
                    format!(
                        "    if is_some(v) {{\n        list_push(out, \"some\")\n        \
                         __iris_state_put_{e}(out, unwrap(v))\n    }} else {{ list_push(out, \"none\") }}\n"
                    ),
                    format!(
                        "    if {word} == \"none\" {{ return none() }}\n    \
                         return some(__iris_state_get_{e}(words, at))\n"
                    ),
                )
            }
            AstType::Result(t, e, _) => {
                let (t, e) = (self.functions_for(t), self.functions_for(e));
                (
                    format!(
                        "    if is_ok(v) {{\n        list_push(out, \"ok\")\n        \
                         __iris_state_put_{t}(out, unwrap(v))\n    }} else {{\n        \
                         list_push(out, \"err\")\n        \
                         __iris_state_put_{e}(out, unwrap_err(v))\n    }}\n"
                    ),
                    format!(
                        "    if {word} == \"ok\" {{ return ok(__iris_state_get_{t}(words, at)) }}\n    \
                         return err(__iris_state_get_{e}(words, at))\n"
                    ),
                )
            }
            AstType::Atomic(t, _) => {
                let e = self.functions_for(t);
                (
                    format!("    __iris_state_put_{e}(out, atomic_load(v))\n"),
                    format!(
                        "    val held = __iris_state_get_{e}(words, at)\n    \
                         val r: {shown} = atomic(held)\n    return r\n"
                    ),
                )
            }
            AstType::Mutex(t, _) => {
                let e = self.functions_for(t);
                (
                    format!(
                        "    val held = mutex_lock(v)\n    __iris_state_put_{e}(out, held)\n    \
                         mutex_unlock(v)\n"
                    ),
                    format!(
                        "    val held = __iris_state_get_{e}(words, at)\n    \
                         val r: {shown} = mutex_new(held)\n    return r\n"
                    ),
                )
            }
            AstType::Tuple(parts, _) => {
                let parts: Vec<usize> = parts.iter().map(|t| self.functions_for(t)).collect();
                let (put, get, names) = in_turn(&parts, |i| format!("v.{i}"));
                (put, format!("{get}    return ({})\n", names.join(", ")))
            }
            AstType::Array { elem, .. } => {
                let e = self.functions_for(elem);
                let n = array_len(ty).unwrap_or(0);
                let each = vec![format!("__iris_state_get_{e}(words, at)"); n];
                (
                    format!("    for i in 0..{n} {{ __iris_state_put_{e}(out, v[i]) }}\n"),
                    format!("    val r: {shown} = [{}]\n    return r\n", each.join(", ")),
                )
            }
            _ => self.record_or_choice(ty, shown),
        }
    }

    fn record_or_choice(&mut self, ty: &AstType, shown: &str) -> (String, String) {
        let (AstType::Named(name, _) | AstType::Generic { name, .. }) = ty else {
            return (String::new(), String::new());
        };
        let short = self.alias(name);
        let types = self.parts(ty).unwrap_or_default();
        let types: Vec<AstType> = types.iter().filter_map(|t| self.named_in_full(t)).collect();
        let parts: Vec<usize> = types.iter().map(|t| self.functions_for(t)).collect();
        if let Some(record) = self.ast.structs.iter().find(|s| s.name.name == *name) {
            let fields: Vec<&str> = record.fields.iter().map(|f| f.name.name.as_str()).collect();
            let (put, get, names) = in_turn(&parts, |i| format!("v.{}", fields[i]));
            let given = fields.iter().zip(&names).map(|(f, v)| format!("{f}: {v}"));
            let given: Vec<String> = given.collect();
            return (
                put,
                format!(
                    "{get}    val r: {shown} = {short} {{ {} }}\n    return r\n",
                    given.join(", ")
                ),
            );
        }
        let Some(choice) = self.ast.enums.iter().find(|e| e.name.name == *name) else {
            return (String::new(), String::new());
        };
        let (mut put, mut get) = (String::from("    when v {\n"), String::new());
        let _ = writeln!(get, "    val which = __iris_state_number(words, at)");
        let mut from = 0;
        for (i, variant) in choice.variants.iter().enumerate() {
            let own = &parts[from..from + variant.fields.len()];
            from += variant.fields.len();
            let of = format!("{short}.{}", variant.name.name);
            let held = |i: usize| format!("held{i}");
            let (put_all, get_all, names) = in_turn(own, held);
            let bound: Vec<String> = (0..own.len()).map(held).collect();
            let (bound, given) = match own.len() {
                0 => (String::new(), String::new()),
                _ => (
                    format!("({})", bound.join(", ")),
                    format!("({})", names.join(", ")),
                ),
            };
            let _ = write!(
                put,
                "        {of}{bound} => {{\n            list_push(out, \"{i}\");\n{put_all}        }},\n"
            );
            let _ = write!(
                get,
                "    if which == {i} {{\n{get_all}        return {of}{given}\n    }}\n"
            );
        }
        put.push_str("    }\n");
        get.push_str("    return panic(\"the text names no variant of this choice\")\n");
        (put, get)
    }
}

/// The length of a fixed array whose elements are written out.
fn array_len(ty: &AstType) -> Option<usize> {
    match ty {
        AstType::Array {
            len,
            len_expr: None,
            ..
        } => Some(*len).filter(|len| (1..=LONGEST_ARRAY).contains(len)),
        _ => None,
    }
}

/// Statements that put `value(0)`, `value(1)`, ... in turn, and ones that get
/// them into variables, whose names are given too.
fn in_turn(parts: &[usize], value: impl Fn(usize) -> String) -> (String, String, Vec<String>) {
    let (mut put, mut get, mut names) = (String::new(), String::new(), Vec::new());
    for (i, k) in parts.iter().enumerate() {
        let _ = writeln!(put, "    __iris_state_put_{k}(out, {})", value(i));
        let _ = writeln!(get, "    val part{i} = __iris_state_get_{k}(words, at)");
        names.push(format!("part{i}"));
    }
    (put, get, names)
}
