//! Leaves the library functions that a program cannot use out of its build.
//!
//! A program that brings `std.ui` brings some two thousand functions, of
//! which it uses a part. Checking, lowering and compiling the others took
//! almost half of the time of a build, and the linker then dropped them.
//!
//! What can be used is decided by words alone: a function stays if its name
//! is written anywhere in the program's own files, in a library's constants,
//! types, implementations or macros, or in another function that stays. How
//! the compiler finds a function -- called, as a method, through its file's
//! name, as a value -- starts from that word, so nothing that a name could
//! mean is missing. Should such a build fail all the same, the program is
//! compiled whole, and that result counts (`compile_program_to_module`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::parser::ast::AstModule;
use crate::parser::lexer::{Spanned, Token};

/// The words of the files parsed so far.
#[derive(Default)]
pub(super) struct Words {
    /// Those outside the functions of the library.
    program: HashSet<String>,
    functions: Vec<Function>,
}

struct Function {
    /// As the merged program names it: `ui_layout__ui_button`.
    full: String,
    name: String,
    words: HashSet<String>,
}

fn add_words(token: &Token, words: &mut HashSet<String>) {
    let mut add = |word: &str| {
        if !words.contains(word) {
            words.insert(word.to_owned());
        }
    };
    match token {
        Token::Ident(name) => add(name),
        // Its placeholders are parsed later.
        Token::FStringLit(text) => text
            .split(|c: char| c != '_' && !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .for_each(add),
        _ => {}
    }
}

impl Words {
    /// Notes the words of the file at `path`, which was parsed to `file`.
    pub(super) fn note(&mut self, path: &Path, tokens: &[Spanned<Token>], file: &AstModule) {
        let library = path.strip_prefix("<stdlib>").ok();
        let Some(library) = library.and_then(|name| name.to_str()?.strip_suffix(".iris")) else {
            for token in tokens {
                add_words(&token.node, &mut self.program);
            }
            return;
        };
        let file_name = library.replace(['.', '-'], "_");
        let mut functions: Vec<_> = file.functions.iter().collect();
        functions.sort_by_key(|f| f.span.start.0);
        let mut rest = tokens;
        for function in functions {
            let start = rest.partition_point(|t| t.span.start.0 < function.span.start.0);
            let end = rest.partition_point(|t| t.span.start.0 < function.span.end.0);
            let end = end.max(start);
            for token in &rest[..start] {
                add_words(&token.node, &mut self.program);
            }
            let mut words = HashSet::new();
            for token in &rest[start..end] {
                add_words(&token.node, &mut words);
            }
            rest = &rest[end..];
            let name = &function.name.name;
            // Its own name is in its declaration, unless that is a word of
            // the language, which cannot be looked for.
            if !words.remove(name) {
                self.program.insert(name.clone());
            }
            self.functions.push(Function {
                full: format!("{file_name}__{name}"),
                name: name.clone(),
                words,
            });
        }
        for token in rest {
            add_words(&token.node, &mut self.program);
        }
    }

    /// The full names of the library functions that nothing names.
    pub(super) fn unused(&self) -> HashSet<&str> {
        let mut by_name: HashMap<&str, Vec<&Function>> = HashMap::new();
        for function in &self.functions {
            by_name.entry(&function.name).or_default().push(function);
        }
        let mut open: Vec<&str> = self.program.iter().map(String::as_str).collect();
        while let Some(word) = open.pop() {
            for function in by_name.remove(word).into_iter().flatten() {
                open.extend(function.words.iter().map(String::as_str));
            }
        }
        let unused = by_name.into_values().flatten();
        unused.map(|function| function.full.as_str()).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::compiler::FileCompiler;

    /// The functions of the library that stay in a program.
    fn kept(source: &str) -> (usize, Vec<String>) {
        let name = format!("iris-words-{}-{}.iris", std::process::id(), source.len());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, source).unwrap();
        let compiler = FileCompiler::new();
        let mut ast = compiler.compile_file_to_ast(&path, &[]).unwrap();
        let all = ast.functions.len();
        compiler.leave_out_unused_library(&mut ast);
        let _ = std::fs::remove_file(&path);
        let names = ast.functions.into_iter().map(|f| f.name.name).collect();
        (all, names)
    }

    #[test]
    fn functions_named_anywhere_stay() {
        // Named in a placeholder of a text only.
        let source = "bring std.math\n\ndef main() -> i64 {\n    \
                      println(f\"{clamp_i64(5, 0, 3)}\")\n    return 0\n}\n";
        let (all, names) = kept(source);
        assert!(names.contains(&"main".to_owned()));
        assert!(names.contains(&"math__clamp_i64".to_owned()), "{names:?}");
        assert!(names.len() < all, "{} of {all}", names.len());
    }

    #[test]
    fn a_program_without_a_library_is_whole() {
        let source =
            "def unused() -> i64 {\n    return 1\n}\n\ndef main() -> i64 {\n    return 0\n}\n";
        assert_eq!(kept(source).1, ["unused", "main"]);
    }
}
