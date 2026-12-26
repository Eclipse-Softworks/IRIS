//! What the standard modules offer a program: the names, their signatures and
//! docs, for completion while the program is still being typed, when it cannot
//! be compiled to find out.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::{ast_type_str, function_signature};
use crate::parser::ast::{AstModule, BringPath};

/// A name that another file can use.
#[derive(Debug, Clone)]
pub(super) struct Offer {
    pub name: String,
    /// LSP CompletionItemKind.
    pub kind: u8,
    pub signature: String,
    pub docs: Option<String>,
}

struct Module {
    name: &'static str,
    offers: Vec<Offer>,
    /// The modules it brings for whoever brings it.
    passes_on: Vec<String>,
}

fn library() -> &'static [Module] {
    static LIBRARY: OnceLock<Vec<Module>> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let modules = crate::stdlib::STDLIB_MODULE_NAMES.iter();
        modules
            .filter_map(|&name| {
                let source = crate::stdlib::stdlib_source(name)?;
                let (ast, _) = crate::compile_with_recovery(source);
                let passes_on = ast.brings.iter().filter(|b| b.is_pub);
                Some(Module {
                    name,
                    offers: offers(&ast),
                    passes_on: passes_on.filter_map(|b| std_name(&b.path)).collect(),
                })
            })
            .collect()
    })
}

/// Reads the library ahead of the first question about it.
pub(super) fn prepare() {
    std::thread::spawn(library);
}

fn std_name(path: &BringPath) -> Option<String> {
    match path {
        BringPath::Stdlib(name) => Some(name.clone()),
        BringPath::File(_) => None,
    }
}

/// The `pub` names of a file.
pub(super) fn offers(ast: &AstModule) -> Vec<Offer> {
    let mut all = Vec::new();
    let mut add = |name: &str, kind, signature, docs: &Option<String>| {
        all.push(Offer {
            name: name.to_owned(),
            kind,
            signature,
            docs: docs.clone().filter(|d| !d.trim().is_empty()),
        });
    };
    for f in ast.functions.iter().filter(|f| f.is_pub) {
        add(&f.name.name, 3, function_signature(f), &f.doc_comment);
    }
    for s in ast.structs.iter().filter(|s| s.is_pub) {
        let fields = s.fields.iter();
        let fields: Vec<_> = fields
            .map(|f| format!("{}: {}", f.name.name, ast_type_str(&f.ty)))
            .collect();
        let text = format!("record {} {{ {} }}", s.name.name, fields.join(", "));
        add(&s.name.name, 22, text, &s.doc_comment);
    }
    for e in ast.enums.iter().filter(|e| e.is_pub) {
        let variants: Vec<_> = e.variants.iter().map(|v| v.name.name.as_str()).collect();
        let text = format!("choice {} {{ {} }}", e.name.name, variants.join(", "));
        add(&e.name.name, 13, text, &e.doc_comment);
    }
    all
}

/// The standard modules a program can use, with those that come along through
/// `pub bring`, and the names it asked for when it did not take all.
pub(super) fn brought(ast: &AstModule) -> Vec<(String, Option<Vec<String>>)> {
    let direct = ast.brings.iter();
    let mut found: Vec<_> = direct
        .filter_map(|b| Some((std_name(&b.path)?, b.items.clone())))
        .collect();
    let mut seen: HashSet<String> = found.iter().map(|(name, _)| name.clone()).collect();
    let modules: HashMap<&str, &Module> = library().iter().map(|m| (m.name, m)).collect();
    let mut at = 0;
    while at < found.len() {
        let (name, items) = found[at].clone();
        for next in modules.get(&*name).into_iter().flat_map(|m| &m.passes_on) {
            if seen.insert(next.clone()) {
                found.push((next.clone(), items.clone()));
            }
        }
        at += 1;
    }
    found
}

/// Whether the letters typed so far can mean `name`: they appear in it in
/// that order, the first at the start of one of its words.
pub(super) fn fits(name: &str, typed: &str) -> bool {
    let name = name.as_bytes();
    let typed = typed.as_bytes();
    let Some(first) = typed.first() else {
        return true;
    };
    (0..name.len()).any(|start| {
        let begins = start == 0 || name[start - 1] == b'_' || name[start].is_ascii_uppercase();
        if !begins || !name[start].eq_ignore_ascii_case(first) {
            return false;
        }
        let mut rest = name[start..].iter();
        let mut typed = typed.iter();
        typed.all(|t| rest.any(|n| n.eq_ignore_ascii_case(t)))
    })
}

/// The library's names that fit what was typed, each with its module. The
/// flag says whether the program has to bring that module first.
pub(super) fn matching(ast: &AstModule, typed: &str) -> Vec<(&'static Offer, &'static str, bool)> {
    let brought: HashMap<_, _> = brought(ast).into_iter().collect();
    let mut found = Vec::new();
    for module in library() {
        // `std.tensorx` is another name for `std.tensor`.
        let there = brought.get(module.name);
        if there.is_none() && (typed.len() < 3 || module.name == "tensorx") {
            continue;
        }
        for offer in &module.offers {
            let asked = there.is_some_and(|items| {
                let mut items = items.iter().flatten().peekable();
                items.peek().is_none() || items.any(|i| *i == offer.name)
            });
            if fits(&offer.name, typed) {
                found.push((offer, module.name, !asked));
            }
        }
    }
    // What the program can use already hides the same name elsewhere.
    found.sort_by_key(|&(_, _, missing)| missing);
    let mut seen = HashSet::new();
    found.retain(|(offer, _, _)| seen.insert(&offer.name));
    found
}

/// Where a new `bring` line goes: after the others, or else under the comment
/// that heads the file. With the text to put there.
pub(super) fn bring_line(source: &str, ast: &AstModule, module: &str) -> (u32, String) {
    let line_of = |byte: usize| source[..byte.min(source.len())].matches('\n').count() as u32;
    if let Some(last) = ast.brings.iter().map(|b| b.span.start.0).max() {
        return (line_of(last as usize) + 1, format!("bring std.{module}\n"));
    }
    let heading = |line: &str| {
        let line = line.trim();
        line.is_empty() || line.starts_with("//") && !line.starts_with("///")
    };
    let above = source.lines().take_while(|line| heading(line)).count();
    let above = above.min(source.matches('\n').count());
    (above as u32, format!("bring std.{module}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(source: &str, typed: &str) -> Vec<(String, &'static str, bool)> {
        let (ast, _) = crate::compile_with_recovery(source);
        let found = matching(&ast, typed).into_iter();
        found
            .map(|(o, module, missing)| (o.name.clone(), module, missing))
            .collect()
    }

    #[test]
    fn letters_fit_from_the_start_of_a_word() {
        assert!(fits("ui_heading", "ui_head"));
        assert!(fits("ui_heading", "uihead"));
        assert!(fits("ui_heading", "head"));
        assert!(fits("UiTone", "tone"));
        assert!(fits("anything", ""));
        assert!(!fits("ui_heading", "eading"));
        assert!(!fits("ui_heading", "headings"));
    }

    #[test]
    fn modules_that_come_along_need_no_bring() {
        let found = names("bring std.ui\n", "ui_card");
        assert!(
            found.contains(&("ui_card".into(), "ui", false)),
            "{found:?}"
        );
        let found = names("bring std.ui\n", "obsidian_theme");
        let theme = ("obsidian_theme".into(), "ui_theme", false);
        assert!(found.contains(&theme), "{found:?}");
    }

    #[test]
    fn other_modules_are_offered_after_three_letters() {
        let kmeans = ("kmeans_fit".to_owned(), "ml", true);
        assert!(names("", "kme").contains(&kmeans));
        assert!(names("", "km").is_empty());
        assert!(names("bring std.ml\n", "km").contains(&("kmeans_fit".into(), "ml", false)));
        // Bringing some names leaves the others to ask for.
        let some = names("bring std.ml.{accuracy}\n", "accuracy");
        assert!(some.contains(&("accuracy".into(), "ml", false)), "{some:?}");
        assert!(names("bring std.ml.{accuracy}\n", "kmeans").contains(&kmeans));
    }

    #[test]
    fn a_new_bring_line_goes_below_the_others_or_the_heading() {
        let place = |source: &str| {
            let (ast, _) = crate::compile_with_recovery(source);
            bring_line(source, &ast, "kv")
        };
        let after = (2, "bring std.kv\n".to_owned());
        assert_eq!(place("bring std.ui\nbring std.fs\n\ndef f() {}\n"), after);
        let head = (2, "bring std.kv\n\n".to_owned());
        assert_eq!(place("// A program.\n\n/// Does it.\ndef f() {}\n"), head);
        assert_eq!(place("def f() {}\n").0, 0);
    }
}
