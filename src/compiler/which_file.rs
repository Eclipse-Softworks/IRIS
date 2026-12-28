//! What a bare name means where more than one file could have the item.
//!
//! A file sees its own items first, then those of the files it brings, the
//! first brought first. Two things about that are easy to get wrong:
//!
//! * two of the files brought offer the same name. The first one is meant,
//!   which a warning says (W0006);
//! * a brought file names an item of the program, or of another file it does
//!   not bring. That works only in programs that happen to have such an item,
//!   so it is refused (E0100).

use std::collections::{HashMap, HashSet};

use super::{AstModule, Names, BUILTIN_TRAITS};
use crate::parser::lexer::Span;

/// Names of items of other files that a file uses, and what is to be said.
#[derive(Debug, Clone, Default)]
pub(crate) struct NameUses {
    /// The files that the program and its files bring.
    pub(crate) files: HashSet<String>,
    /// Items another file keeps to itself, by their full names.
    pub(crate) private: Vec<(String, Span)>,
    pub(crate) unseen: Vec<Unseen>,
    pub(crate) doubled: Vec<Doubled>,
}

/// A brought file's use of an item it cannot see.
#[derive(Debug, Clone)]
pub(crate) struct Unseen {
    pub(crate) item: String,
    /// The file that has the item; `None` for the program.
    pub(crate) of: Option<String>,
    /// The file that uses it.
    pub(crate) by: String,
    pub(crate) at: Span,
}

/// A use of a name that two of the files brought offer.
#[derive(Debug, Clone)]
pub(crate) struct Doubled {
    pub(crate) item: String,
    /// The file whose item is meant, and the other one.
    pub(crate) meant: String,
    pub(crate) other: String,
    pub(crate) at: Span,
}

impl NameUses {
    pub(crate) fn append(&mut self, mut more: Self) {
        self.files.extend(more.files);
        self.private.append(&mut more.private);
        self.unseen.append(&mut more.unseen);
        self.doubled.append(&mut more.doubled);
    }

    /// Notes that a file names `item` at `at`. Each name is noted once.
    pub(super) fn note(&mut self, item: &str, at: Span, others: &Others) {
        // The file's own name, which stands before its constants in a pattern.
        if item == others.file {
            return;
        }
        if let Some(of) = others.unseen.get(item) {
            if !self.unseen.iter().any(|u| u.item == item) {
                self.unseen.push(Unseen {
                    item: item.to_owned(),
                    of: of.clone(),
                    by: others.file.clone(),
                    at,
                });
            }
        } else if let Some((meant, other)) = others.doubled.get(item) {
            if !self.doubled.iter().any(|d| d.item == item) {
                self.doubled.push(Doubled {
                    item: item.to_owned(),
                    meant: meant.clone(),
                    other: other.clone(),
                    at,
                });
            }
        }
    }
}

/// The bare names of other files' items that a file has to be careful with.
#[derive(Default)]
pub(super) struct Others {
    file: String,
    /// Those it cannot see, with the file that has them.
    unseen: HashMap<String, Option<String>>,
    /// Those that two of the files it brings offer.
    doubled: HashMap<String, (String, String)>,
}

impl Others {
    /// What a file has to be careful with that brings two files with the
    /// names `doubled`.
    pub(super) fn with(self, doubled: HashMap<String, (String, String)>) -> Self {
        Self { doubled, ..self }
    }

    pub(super) fn has(&self, item: &str) -> bool {
        self.unseen.contains_key(item) || self.doubled.contains_key(item)
    }
}

/// Every file's items by their bare names, and the files each one brings.
pub(super) struct Files {
    items: HashMap<String, HashSet<String>>,
    /// The program's own.
    program: HashSet<String>,
    brings: HashMap<String, Vec<String>>,
    /// Those of them that a file brings with `pub bring`.
    passes_on: HashMap<String, Vec<String>>,
}

impl Files {
    pub(super) fn new(program: &AstModule, files: &[(String, AstModule)]) -> Self {
        let bare = |name: &str, file: &AstModule| {
            let prefix = format!("{name}__");
            let own = |item: String| {
                item.strip_prefix(&prefix)
                    .map_or(item.clone(), str::to_owned)
            };
            all_items(file).map(own).collect()
        };
        let brings = |(name, file): &(String, AstModule)| {
            let brings = file.module_brings.get(name).cloned().unwrap_or_default();
            (name.clone(), brings)
        };
        let passes_on = |(name, file): &(String, AstModule)| {
            let public = file.brings.iter().filter(|b| b.is_pub).cloned();
            let public: Vec<_> = public.collect();
            (name.clone(), crate::lower::bring_prefixes(&public))
        };
        Self {
            items: files.iter().map(|(n, f)| (n.clone(), bare(n, f))).collect(),
            program: all_items(program).collect(),
            brings: files.iter().map(brings).collect(),
            passes_on: files.iter().map(passes_on).collect(),
        }
    }

    /// What the brought file `name` cannot see. `None` of the other files'
    /// items are in it when a file that it brings is not known by the name it
    /// has there, as with some packages.
    pub(super) fn unseen_from(&self, name: &str) -> Others {
        let mut seen = self.reached_from(name);
        seen.push(name);
        let in_sight = |item: &str| {
            let of = |file: &&str| self.items.get(*file).is_some_and(|i| i.contains(item));
            seen.iter().any(of) || is_the_languages(item)
        };
        let mut unseen = HashMap::new();
        let mut hide = |items: &HashSet<String>, of: Option<&String>| {
            for item in items.iter().filter(|item| !in_sight(item)) {
                unseen.insert(item.clone(), of.cloned());
            }
        };
        let known = |file: &str| {
            let mut brings = self.brings.get(file).into_iter().flatten();
            brings.all(|b| self.is_a_file(b))
        };
        if seen.iter().all(|file| known(file)) {
            let mut others: Vec<&String> = self.items.keys().collect();
            others.retain(|file| !seen.contains(&file.as_str()));
            others.sort();
            for file in others {
                hide(&self.items[file], Some(file));
            }
        }
        hide(&self.program, None);
        Others {
            file: name.to_owned(),
            unseen,
            ..Others::default()
        }
    }

    /// The files that `name` brings, and those that they bring, nearest first.
    pub(super) fn reached_from<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        self.reached_through(name, &self.brings)
    }

    /// The files whose items come before the language's own of the same name
    /// in the file `name`: those it brings, and those that they pass on with
    /// `pub bring`, nearest first.
    pub(super) fn before_the_languages<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        self.reached_through(name, &self.passes_on)
    }

    /// The files that `name` brings, and those that `further` leads to from
    /// them, nearest first.
    fn reached_through<'a>(
        &'a self,
        name: &'a str,
        further: &'a HashMap<String, Vec<String>>,
    ) -> Vec<&'a str> {
        let mut reached = Vec::new();
        let mut from = vec![name];
        let mut leads_to = &self.brings;
        while !from.is_empty() {
            let brings = from.iter().filter_map(|file| leads_to.get(*file));
            let mut next: Vec<&str> = Vec::new();
            for brought in brings.flatten().map(String::as_str) {
                let new =
                    brought != name && !reached.contains(&brought) && !next.contains(&brought);
                if new && self.items.contains_key(brought) {
                    next.push(brought);
                }
            }
            reached.extend(&next);
            from = next;
            leads_to = further;
        }
        reached
    }

    /// `std.a.b` can be written `a_b` and `b`, and has only one of the names.
    fn is_a_file(&self, prefix: &str) -> bool {
        let last = |file: &String| file.rsplit('_').next() == Some(prefix);
        self.items.contains_key(prefix) || self.items.keys().any(last)
    }
}

/// The names that two of `offers`, the files brought and their items in full,
/// have. `own` are those that the file itself declares.
pub(super) fn doubled<'a>(
    offers: impl Iterator<Item = (&'a String, &'a Names)>,
    own: &HashSet<String>,
) -> HashMap<String, (String, String)> {
    let mut first: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut doubled = HashMap::new();
    for (file, names) in offers {
        for (item, full) in &names.full {
            let (meant, its_name) = *first.entry(item).or_insert((file, full));
            let twice = its_name != full && !own.contains(item) && !is_the_languages(item);
            if twice && !doubled.contains_key(item) {
                doubled.insert(item.clone(), (meant.to_owned(), file.clone()));
            }
        }
    }
    doubled
}

/// The items a file declares, and those of its `mod` blocks, which are found
/// first in the block.
pub(super) fn declared_anywhere(ast: &AstModule) -> HashSet<String> {
    fn blocks(modules: &[crate::parser::ast::AstModuleDef], out: &mut HashSet<String>) {
        for m in modules {
            out.extend(m.functions.iter().map(|f| f.name.name.clone()));
            out.extend(m.structs.iter().map(|s| s.name.name.clone()));
            out.extend(m.enums.iter().map(|e| e.name.name.clone()));
            out.extend(m.consts.iter().map(|c| c.name.name.clone()));
            out.extend(m.type_aliases.iter().map(|a| a.name.clone()));
            out.extend(m.traits.iter().map(|t| t.name.name.clone()));
            blocks(&m.modules, out);
        }
    }
    let mut names = all_items(ast).collect();
    blocks(&ast.modules, &mut names);
    names
}

fn all_items(ast: &AstModule) -> impl Iterator<Item = String> + '_ {
    let operations = ast.effects.iter().flat_map(|e| &e.operations);
    Names::declared(ast, "")
        .full
        .into_keys()
        .chain(ast.state_vars.iter().map(|v| v.name.name.clone()))
        .chain(ast.extern_fns.iter().map(|f| f.name.name.clone()))
        .chain(ast.effects.iter().map(|e| e.name.name.clone()))
        .chain(operations.map(|o| o.name.name.clone()))
}

/// The language's own names keep their rules (#15, #199).
pub(super) fn is_the_languages(name: &str) -> bool {
    crate::lower::typeck::is_builtin_call_name(name) || BUILTIN_TRAITS.contains(&name)
}
