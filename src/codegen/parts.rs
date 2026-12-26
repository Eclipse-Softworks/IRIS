//! Cuts the LLVM IR of a program into parts that compile on their own.
//!
//! LLVM took most of the time of building a larger program, on one core,
//! and all of it again after a one-line edit. [`split`] first leaves out the
//! functions that `main` cannot reach -- the linker dropped them before --
//! and then puts the others into parts, by the file they come from. The parts
//! are compiled at the same time, and one that reads as before is taken from
//! the object cache (`compile_parts` in `build.rs`).
//!
//! - A part declares what another defines. A small function is also copied
//!   there (`available_externally`), so that it can still be inlined.
//! - String constants are numbered through the program, so one more of them
//!   would change every part. They are named by their text instead.
//!
//! The text is the one that `llvm_ir.rs` writes, not any LLVM IR: `split`
//! returns `None` for a line it does not know, and the program is compiled
//! whole.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write;

use sha2::{Digest, Sha256};

/// A function up to this many lines is copied to the parts that call it.
const COPIED_LINES: usize = 30;

struct Function<'a> {
    text: &'a str,
    lines: usize,
    /// The names it mentions, each once.
    uses: Vec<&'a str>,
}

impl Function<'_> {
    fn header(&self) -> &str {
        self.text.lines().next().unwrap_or_default()
    }

    fn is_internal(&self) -> bool {
        self.text.starts_with("define internal ")
    }

    /// A helper of the generated code, which every part can have for itself.
    /// Others may be compared by address.
    fn is_local(&self) -> bool {
        let header = self.header();
        let after = header.rsplit(')').next().unwrap_or_default();
        self.is_internal() && (after.contains("alwaysinline") || after.contains("cold"))
    }

    fn is_copied(&self) -> bool {
        self.lines <= COPIED_LINES && !self.header().contains("noinline")
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    /// Every part has its own.
    Copied,
    /// One part defines it.
    Single,
}

struct Global<'a> {
    text: &'a str,
    kind: Kind,
    uses: Vec<&'a str>,
}

/// Calls `found` with each global name in `text`, without its `@`, and where
/// it is. Texts in quotes and comments hold none.
fn names<'a>(text: &'a str, mut found: impl FnMut(&'a str, usize)) {
    let bytes = text.as_bytes();
    let to_quote = |from: usize| {
        let rest = bytes.get(from..).unwrap_or_default();
        from + rest.iter().position(|b| *b == b'"').unwrap_or(rest.len())
    };
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => at = to_quote(at + 1) + 1,
            b';' => {
                let rest = &bytes[at..];
                at += rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            }
            b'@' if bytes.get(at + 1) == Some(&b'"') => {
                let end = (to_quote(at + 2) + 1).min(bytes.len());
                found(&text[at + 1..end], at + 1);
                at = end;
            }
            b'@' => {
                let word = |b: &u8| b.is_ascii_alphanumeric() || b"_.$-".contains(b);
                let rest = &bytes[at + 1..];
                let end = at + 1 + rest.iter().position(|b| !word(b)).unwrap_or(rest.len());
                found(&text[at + 1..end], at + 1);
                at = end;
            }
            _ => at += 1,
        }
    }
}

fn uses(text: &str) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    names(text, |name, _| {
        if seen.insert(name) {
            list.push(name);
        }
    });
    list
}

/// The name that a line starting with `@` or a function header is about.
fn first_name(text: &str) -> Option<&str> {
    let mut first = None;
    names(text, |name, _| {
        first.get_or_insert(name);
    });
    first
}

/// `declare ...` for a function defined elsewhere.
fn declaration(header: &str, name: &str) -> Option<String> {
    let rest = header.strip_prefix("define ")?;
    let rest = rest.strip_prefix("internal ").unwrap_or(rest);
    let (returns, rest) = rest.split_once(&format!("@{name}("))?;
    let mut depth = 1;
    let mut parameters = vec![String::new()];
    let mut after = "";
    for (at, c) in rest.char_indices() {
        match c {
            '(' | '[' | '{' | '<' => depth += 1,
            ')' | ']' | '}' | '>' => depth -= 1,
            ',' if depth == 1 => {
                parameters.push(String::new());
                continue;
            }
            _ => {}
        }
        if depth == 0 {
            after = &rest[at + 1..];
            break;
        }
        parameters.last_mut()?.push(c);
    }
    let types: Vec<&str> = parameters
        .iter()
        .map(|parameter| match parameter.trim().rsplit_once(' ') {
            Some((ty, own)) if own.starts_with('%') => ty,
            _ => parameter.trim(),
        })
        .collect();
    let nounwind = after.split_whitespace().any(|word| word == "nounwind");
    let after = if nounwind { " nounwind" } else { "" };
    Some(format!(
        "declare {returns}@{name}({}){after}\n",
        types.join(", ")
    ))
}

/// The words before the type of a global, its type, and what follows.
fn global_parts(text: &str) -> Option<(&str, &str, &str)> {
    let value = text.split_once(" = ")?.1;
    let at = ["global ", "constant "].iter().find_map(|word| {
        let at = value.find(word)?;
        // Not one inside the value.
        let plain = value[..at]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _()".contains(c));
        plain.then_some(at + word.len())
    })?;
    let rest = &value[at..];
    let mut depth = 0;
    let end = rest
        .char_indices()
        .find_map(|(i, c)| {
            match c {
                '[' | '{' | '<' | '(' => depth += 1,
                ']' | '}' | '>' | ')' => depth -= 1,
                ' ' | ',' if depth == 0 => return Some(i),
                _ => {}
            }
            None
        })
        .unwrap_or(rest.len());
    Some((&value[..at], &rest[..end], &rest[end..]))
}

struct Program<'a> {
    /// Types, metadata and the target: every part has them.
    shared: String,
    declared: HashMap<&'a str, &'a str>,
    globals: HashMap<&'a str, Global<'a>>,
    functions: HashMap<&'a str, Function<'a>>,
    /// The functions as they were written.
    order: Vec<&'a str>,
    /// `llvm.global_ctors` and the like, which stay whatever uses them.
    lists: Vec<&'a str>,
}

fn read(ir: &str) -> Option<Program<'_>> {
    let mut program = Program {
        shared: String::new(),
        declared: HashMap::new(),
        globals: HashMap::new(),
        functions: HashMap::new(),
        order: Vec::new(),
        lists: Vec::new(),
    };
    let mut rest = ir;
    while !rest.is_empty() {
        let end = rest.find('\n').map_or(rest.len(), |at| at + 1);
        let line = &rest[..end];
        let word = line.split_whitespace().next().unwrap_or_default();
        match word {
            "define" => {
                let end = rest.find("\n}")? + 2;
                let text = &rest[..end];
                let name = first_name(line)?;
                program.order.push(name);
                let function = Function {
                    text,
                    lines: text.lines().count(),
                    uses: uses(text),
                };
                if !line.trim_end().ends_with('{')
                    || program.functions.insert(name, function).is_some()
                {
                    return None;
                }
                rest = rest[end..].trim_start_matches(['\r', '\n']);
                continue;
            }
            "declare" => {
                program.declared.insert(first_name(line)?, line);
            }
            "target" | "attributes" => program.shared += line,
            _ if word.is_empty() || word.starts_with(';') => {}
            _ if word.starts_with('%') || word.starts_with('!') => program.shared += line,
            _ if word.starts_with('@') => {
                let name = first_name(line)?;
                let value = line.split_once(" = ")?.1;
                if value.starts_with("appending ") {
                    program.lists.push(name);
                }
                let own = value.starts_with("private ") || value.starts_with("internal ");
                let copied = own && value.contains(" unnamed_addr constant ");
                let known = own
                    || ["external ", "global ", "constant ", "appending "]
                        .iter()
                        .any(|start| value.starts_with(start));
                if !known || value.contains("thread_local") {
                    return None;
                }
                let kind = if copied || value.starts_with("external ") {
                    Kind::Copied
                } else {
                    Kind::Single
                };
                let uses = uses(line)
                    .into_iter()
                    .filter(|used| *used != name)
                    .collect();
                let text = line.trim_end();
                program.globals.insert(name, Global { text, kind, uses });
            }
            _ => return None,
        }
        rest = &rest[end..];
    }
    Some(program)
}

impl<'a> Program<'a> {
    fn uses(&self, name: &str) -> &[&'a str] {
        if let Some(function) = self.functions.get(name) {
            return &function.uses;
        }
        self.globals.get(name).map_or(&[], |global| &global.uses)
    }

    /// Everything that `main` can reach.
    fn reached(&self) -> HashSet<&'a str> {
        let mut open = vec!["main"];
        open.extend(&self.lists);
        let mut reached = HashSet::new();
        while let Some(name) = open.pop() {
            if reached.insert(name) {
                open.extend(self.uses(name));
            }
        }
        reached
    }

    /// Names that do not depend on what else is in the program.
    fn renamed(&self) -> HashMap<&'a str, String> {
        let mut renamed = HashMap::new();
        for (name, global) in &self.globals {
            let numbered = name.strip_prefix(".str.");
            // The object made from a constant, once it is needed.
            let object_of = numbered.and_then(|rest| rest.strip_prefix("cache."));
            let (letter, constant) = match object_of {
                Some(number) if global.text.ends_with(" = private global ptr null") => {
                    ("o", self.globals.get(format!(".str.{number}").as_str()))
                }
                None if numbered.is_some() && global.kind == Kind::Copied => ("s", Some(global)),
                _ => continue,
            };
            let Some(constant) = constant.filter(|constant| constant.uses.is_empty()) else {
                continue;
            };
            let Some((_, value)) = constant.text.split_once(" = ") else {
                continue;
            };
            let mut new = format!(".{letter}.");
            for byte in &Sha256::digest(value.as_bytes())[..12] {
                let _ = write!(new, "{byte:02x}");
            }
            renamed.insert(*name, new);
        }
        renamed
    }

    /// The part a function belongs to: the file it comes from.
    fn group(name: &str) -> &str {
        let name = name.trim_matches('"');
        for made in ["__lambda", "__iris_native_drop"] {
            if name.starts_with(made) {
                return made;
            }
        }
        name.split_once("__").map_or("", |(file, _)| file)
    }
}

/// The program in parts of about `part_lines` lines, or in one part when it
/// is not larger. `None` when the text has something unknown in it.
pub(crate) fn split(ir: &str, part_lines: usize) -> Option<Vec<String>> {
    let program = read(ir)?;
    program.functions.get("main")?;
    let reached = program.reached();
    let live: Vec<&str> = program
        .order
        .iter()
        .copied()
        .filter(|name| reached.contains(name))
        .collect();
    let total: usize = live.iter().map(|name| program.functions[name].lines).sum();

    // What each part defines. The first one is that of `main`.
    let mut parts: Vec<Vec<&str>> = vec![Vec::new()];
    let mut open: HashMap<&str, (usize, usize)> = HashMap::from([("", (0, 0))]);
    for name in live {
        let function = &program.functions[name];
        if function.is_local() {
            continue;
        }
        let group = match total <= part_lines || name == "main" {
            true => "",
            false => Program::group(name),
        };
        let (part, lines) = open.entry(group).or_insert_with(|| {
            parts.push(Vec::new());
            (parts.len() - 1, 0)
        });
        if *lines > 0 && *lines + function.lines > part_lines && total > part_lines {
            parts.push(Vec::new());
            (*part, *lines) = (parts.len() - 1, 0);
        }
        *lines += function.lines;
        // `main` stays in the first part, wherever its file goes on.
        let part = if name == "main" { 0 } else { *part };
        parts[part].push(name);
    }

    // What each one needs besides, and who uses what one part must define.
    let mut needs: Vec<BTreeSet<&str>> = Vec::new();
    let mut users: HashMap<&str, usize> = HashMap::new();
    for (index, defined) in parts.iter().enumerate() {
        let own: HashSet<&str> = defined.iter().copied().collect();
        let mut needed = BTreeSet::new();
        let mut open: Vec<&str> = defined.clone();
        if index == 0 {
            open.extend(&program.lists);
            needed.extend(&program.lists);
        }
        while let Some(name) = open.pop() {
            let has_text = match program.functions.get(name) {
                Some(f) => own.contains(name) || f.is_local() || f.is_copied(),
                None => program.globals.contains_key(name),
            };
            if !has_text {
                continue;
            }
            for used in program.uses(name) {
                if !own.contains(used) && needed.insert(*used) {
                    open.push(*used);
                }
            }
        }
        for name in own.iter().chain(&needed) {
            *users.entry(*name).or_default() += 1;
        }
        needs.push(needed);
    }
    // The first part defines the globals that several parts use.
    let several = |name: &str| users.get(name).is_some_and(|count| *count > 1);
    let shared: Vec<&str> = program
        .globals
        .iter()
        .filter(|(name, global)| global.kind == Kind::Single && several(name))
        .map(|(name, _)| *name)
        .collect();
    let mut open = shared.clone();
    needs[0].extend(&shared);
    while let Some(name) = open.pop() {
        for used in program.uses(name) {
            // Its value names something that the first part does not have.
            if !parts[0].contains(used) && needs[0].insert(*used) {
                if program.functions.get(used).is_some_and(|f| f.is_internal()) {
                    return None;
                }
                open.push(*used);
            }
        }
    }

    let renamed = program.renamed();
    let mut texts = Vec::new();
    for (index, defined) in parts.iter().enumerate() {
        let mut head = program.shared.clone();
        let mut body = String::new();
        let mut written = HashSet::new();
        for name in &needs[index] {
            // Two constants with the same text have one name.
            if renamed.get(name).is_some_and(|new| !written.insert(new)) {
                continue;
            }
            if let Some(global) = program.globals.get(name) {
                let (before, ty, after) = global_parts(global.text)?;
                let line = if global.kind == Kind::Copied || !several(name) {
                    format!("{}\n", global.text)
                } else if index > 0 {
                    let word = if before.ends_with("constant ") {
                        "constant"
                    } else {
                        "global"
                    };
                    format!("@{name} = external {word} {ty}\n")
                } else {
                    let before = before
                        .strip_prefix("private ")
                        .or_else(|| before.strip_prefix("internal "))
                        .map_or(before.to_owned(), |rest| format!("hidden {rest}"));
                    format!("@{name} = {before}{ty}{after}\n")
                };
                add(&mut head, &line, &renamed);
            } else if let Some(function) = program.functions.get(name) {
                if function.is_local() {
                    add(&mut body, function.text, &renamed);
                } else if function.is_copied() {
                    let rest = function.text.strip_prefix("define ")?;
                    let rest = rest.strip_prefix("internal ").unwrap_or(rest);
                    body += "define available_externally ";
                    add(&mut body, rest, &renamed);
                } else {
                    head += &declaration(function.header(), name)?;
                    continue;
                }
                body += "\n\n";
            } else if let Some(line) = program.declared.get(name) {
                head += line.trim_end();
                head += "\n";
            } else if !name.starts_with("llvm.") {
                return None;
            }
        }
        for name in defined {
            let function = &program.functions[name];
            if function.is_internal() && several(name) {
                body += "define hidden ";
                let rest = function.text.strip_prefix("define internal ")?;
                add(&mut body, rest, &renamed);
            } else {
                add(&mut body, function.text, &renamed);
            }
            body += "\n\n";
        }
        texts.push(format!("{head}\n{body}"));
    }
    Some(texts)
}

/// Appends `text` with the names in `renamed` replaced.
fn add(to: &mut String, text: &str, renamed: &HashMap<&str, String>) {
    let mut done = 0;
    names(text, |name, at| {
        if let Some(new) = renamed.get(name) {
            to.push_str(&text[done..at]);
            to.push_str(new);
            done = at + name.len();
        }
    });
    to.push_str(&text[done..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = r#"; it's "a comment
target triple = "x86_64-pc-windows-gnu"
%app__Row = type { i64, ptr }

@.str.0 = private unnamed_addr constant [6 x i8] c"@.str\00", align 1
@.str.cache.0 = private global ptr null
@.str.1 = private unnamed_addr constant [2 x i8] c"b\00", align 1
@.str.cache.1 = private global ptr null
@state = internal global [2 x i64] zeroinitializer, align 16
@llvm.global_ctors = appending global [1 x { i32, ptr, ptr }] [{ i32, ptr, ptr } { i32 1, ptr @app__start, ptr null }]

declare ptr @iris_intern_lit(ptr, ptr, i64)
declare void @iris_unused()

define internal i64 @twice(i64 %x) alwaysinline {
  %y = add i64 %x, %x
  ret i64 %y
}

define internal void @app__start() {
  store i64 1, ptr @state
  ret void
}

define internal void @__iris_native_drop_1(ptr %p) {
BIG
  ret void
}

define ptr @ui__small(ptr noalias %p.a, i64 %p.n) nounwind align 32 {
  %v = call ptr @iris_intern_lit(ptr @.str.cache.0, ptr @.str.0, i64 5) ; "@main
  store i64 2, ptr @state
  ret ptr %v
}

define %app__Row @ui__large(ptr %p.a, { i64, ptr } %p.b) nounwind {
BIG
  %n = call i64 @twice(i64 2)
  %d = call ptr @ui__small(ptr @__iris_native_drop_1, i64 %n)
  ret %app__Row zeroinitializer
}

define void @ui__unused() {
  %v = call ptr @iris_intern_lit(ptr @.str.cache.1, ptr @.str.1, i64 1)
  ret void
}

define i32 @main() {
  %a = call ptr @ui__small(ptr null, i64 1)
  %b = call %app__Row @ui__large(ptr @__iris_native_drop_1, { i64, ptr } zeroinitializer)
  %c = call i64 @twice(i64 1)
  ret i32 0
}
!0 = !{!"a ; @main"}
"#;

    fn program() -> String {
        let big: Vec<String> = (0..40)
            .map(|i| format!("  %b{i} = add i64 {i}, 1"))
            .collect();
        PROGRAM.replace("BIG", &big.join("\n"))
    }

    /// Checks the parts, joined, against LLVM when it is there.
    fn compiles(parts: &[String]) {
        if !crate::codegen::llvm_c_api::is_llvm_c_api_available() {
            return;
        }
        for part in parts {
            crate::codegen::llvm_c_api::compile_llvm_ir_to_object_bytes_optimized(
                part,
                Some("x86_64-pc-windows-gnu"),
                "default<O2>",
            )
            .unwrap_or_else(|e| panic!("{e}\n{part}"));
        }
    }

    #[test]
    fn a_small_program_is_one_part_without_what_is_not_used() {
        let parts = split(&program(), 10_000).unwrap();
        assert_eq!(parts.len(), 1);
        assert!(!parts[0].contains("ui__unused") && !parts[0].contains("iris_unused"));
        assert!(parts[0].contains("define ptr @ui__small("));
        // The text of the constant is as it was, its name is not.
        assert!(parts[0].contains(r#"c"@.str\00""#) && !parts[0].contains("@.str.0"));
        assert!(parts[0].contains("@app__start"));
        compiles(&parts);
    }

    #[test]
    fn parts_declare_or_copy_what_others_define() {
        let parts = split(&program(), 60).unwrap();
        assert!(parts.len() > 2, "{}", parts.len());
        compiles(&parts);
        let count = |text: &str| parts.iter().filter(|p| p.contains(text)).count();
        assert_eq!(count("define i32 @main("), 1);
        assert!(parts[0].contains("define i32 @main("));
        assert_eq!(count("define %app__Row @ui__large("), 1);
        assert!(parts[0].contains("declare %app__Row @ui__large(ptr, { i64, ptr }) nounwind"));
        assert!(parts[0].contains("define available_externally ptr @ui__small("));
        assert_eq!(count("define hidden void @__iris_native_drop_1("), 1);
        assert!(parts[0].contains("declare void @__iris_native_drop_1(ptr)"));
        assert!(count("define internal i64 @twice(") > 1);
        assert_eq!(
            count("@state = hidden global [2 x i64] zeroinitializer, align 16"),
            1
        );
        assert!(count("@state = external global [2 x i64]") > 0);
        assert_eq!(count("@llvm.global_ctors = "), 1);
    }

    #[test]
    fn one_more_text_leaves_the_other_parts_alone() {
        let before = program();
        // The new text takes the number of an old one.
        let after = before
            .replace(".str.1", ".str.2")
            .replace(".str.cache.1", ".str.cache.2")
            .replace(".str.0", ".str.1")
            .replace(".str.cache.0", ".str.cache.1")
            .replace(
                "\n\ndeclare ptr",
                "\n@.str.0 = private unnamed_addr constant [4 x i8] c\"new\\00\", align 1\n\ndeclare ptr",
            )
            .replace("  ret i32 0", "  store i64 0, ptr @.str.0\n  ret i32 0");
        let before = split(&before, 60).unwrap();
        let after = split(&after, 60).unwrap();
        assert_ne!(before[0], after[0]);
        assert_eq!(before[1..], after[1..]);
    }

    #[test]
    fn unknown_text_is_not_split() {
        assert!(split(&format!("module asm \"nop\"\n{}", program()), 60).is_none());
        assert!(split("define i64 @other() {\n  ret i64 0\n}\n", 60).is_none());
        let unknown = program().replace("@twice(i64 2)", "@nowhere(i64 2)");
        assert!(split(&unknown, 60).is_none());
    }
}
