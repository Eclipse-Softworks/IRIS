//! The names in all files of the opened folders: for finding one anywhere (`workspace/symbol`), and
//! from a trait to what implements it (`textDocument/implementation`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::fs_path_to_uri;
use crate::parser::lexer::Span;

/// More files than this are left out. A folder that large is hardly one of IRIS programs.
const MOST_FILES: usize = 5000;
const MOST_FOUND: usize = 300;

/// A line and a column as the editor counts them.
pub(super) type Place = (u32, u32);

#[derive(Clone)]
pub(super) struct Item {
    pub name: String,
    /// LSP SymbolKind.
    pub kind: u8,
    /// The type of a method, or the trait and type of an `impl`.
    pub within: String,
    /// The trait that an `impl`, or a method in one, is for: empty for the type's own.
    of_trait: String,
    of_type: String,
    /// An `impl` as a whole. It is no name to search for.
    is_impl: bool,
    pub from: Place,
    pub to: Place,
}

struct File {
    changed: Option<SystemTime>,
    size: u64,
    items: Vec<Item>,
}

/// The folders that are open in the editor, and what their files have.
#[derive(Default)]
pub(super) struct Workspace {
    pub roots: Vec<PathBuf>,
    files: HashMap<PathBuf, File>,
}

impl Workspace {
    /// Reads the files that are new or changed.
    fn refresh(&mut self) {
        let mut found = Vec::new();
        for root in &self.roots {
            iris_files(root, &mut found);
        }
        let known = std::mem::take(&mut self.files);
        let mut changed = Vec::new();
        let mut files: HashMap<PathBuf, File> = HashMap::with_capacity(found.len());
        for (path, time, size) in found {
            match known.get(&path) {
                Some(old) if old.changed == time && old.size == size => {}
                _ => changed.push((path.clone(), time, size)),
            }
            files.insert(
                path,
                File {
                    changed: time,
                    size,
                    items: Vec::new(),
                },
            );
        }
        for (path, old) in known {
            if let Some(file) = files.get_mut(&path) {
                file.items = old.items;
            }
        }
        let workers = std::thread::available_parallelism().map_or(4, usize::from);
        let part = changed.len().div_ceil(workers).max(1);
        let read = std::thread::scope(|scope| {
            let parts: Vec<_> = changed
                .chunks(part)
                .map(|part| {
                    let read = |(path, ..): &(PathBuf, _, _)| {
                        let text = std::fs::read_to_string(path).unwrap_or_default();
                        (path.clone(), items_of(&text))
                    };
                    let all = move || part.iter().map(read).collect::<Vec<_>>();
                    std::thread::Builder::new()
                        .stack_size(crate::COMPILER_STACK_BYTES)
                        .spawn_scoped(scope, all)
                })
                .filter_map(Result::ok)
                .collect();
            let joined = parts.into_iter().filter_map(|part| part.join().ok());
            joined.flatten().collect::<Vec<_>>()
        });
        for (path, items) in read {
            if let Some(file) = files.get_mut(&path) {
                file.items = items;
            }
        }
        self.files = files;
    }

    /// Every item with the file it is in. `open` has the texts as they are in the editor.
    fn items(&mut self, open: &HashMap<String, String>) -> Vec<(String, Item)> {
        self.refresh();
        let same = |a: &str| super::percent_decode(a).to_lowercase();
        let edited: Vec<String> = open.keys().map(|uri| same(uri)).collect();
        let mut all = Vec::new();
        for (uri, text) in open {
            all.extend(items_of(text).into_iter().map(|item| (uri.clone(), item)));
        }
        for (path, file) in &self.files {
            let uri = fs_path_to_uri(&path.to_string_lossy());
            if !edited.contains(&same(&uri)) {
                all.extend(file.items.iter().map(|item| (uri.clone(), item.clone())));
            }
        }
        all
    }

    /// The items whose names have the letters of `wanted` in their order, the best first.
    pub(super) fn search(
        &mut self,
        wanted: &str,
        open: &HashMap<String, String>,
    ) -> Vec<(String, Item)> {
        let mut found: Vec<_> = self
            .items(open)
            .into_iter()
            .filter(|(_, item)| !item.is_impl)
            .filter_map(|(uri, item)| Some((how_far(&item.name, wanted)?, uri, item)))
            .collect();
        found.sort_by(|a, b| {
            let key = |(far, uri, item): &(_, String, Item)| {
                (
                    *far,
                    item.name.len(),
                    item.name.clone(),
                    uri.clone(),
                    item.from,
                )
            };
            key(a).cmp(&key(b))
        });
        found.truncate(MOST_FOUND);
        found
            .into_iter()
            .map(|(_, uri, item)| (uri, item))
            .collect()
    }

    /// What implements `name`: the `impl`s of a trait, those for a type, or the methods with that
    /// name that belong to a trait.
    pub(super) fn implementations(
        &mut self,
        name: &str,
        open: &HashMap<String, String>,
    ) -> Vec<(String, Item)> {
        let items = self.items(open);
        let kinds: [&dyn Fn(&Item) -> bool; 3] = [
            &|i| i.is_impl && i.of_trait == name,
            &|i| i.is_impl && i.of_type == name,
            &|i| !i.is_impl && i.name == name && !i.of_trait.is_empty(),
        ];
        let mut found = Vec::new();
        for fits in kinds {
            found = items.iter().filter(|(_, i)| fits(i)).cloned().collect();
            if !found.is_empty() {
                break;
            }
        }
        found.sort_by(|(a, x), (b, y)| (a, x.from).cmp(&(b, y.from)));
        found
    }
}

/// How well `name` fits: 0 for the name itself, `None` if letters are missing.
fn how_far(name: &str, wanted: &str) -> Option<u8> {
    let (name, wanted) = (name.to_lowercase(), wanted.to_lowercase());
    if name == wanted {
        return Some(0);
    }
    if name.starts_with(&wanted) {
        return Some(1);
    }
    if name.contains(&wanted) {
        return Some(2);
    }
    let mut letters = name.chars();
    let all = wanted.chars().all(|w| letters.any(|n| n == w));
    all.then_some(3)
}

/// The IRIS files under `dir`, without what tools have put there.
fn iris_files(dir: &Path, found: &mut Vec<(PathBuf, Option<SystemTime>, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if found.len() >= MOST_FILES {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            let made_by_tools = ["target", "node_modules", "dist", "build"];
            if !name.starts_with('.') && !made_by_tools.contains(&&*name) {
                iris_files(&entry.path(), found);
            }
        } else if name.ends_with(".iris") {
            let about = entry.metadata().ok();
            let size = about.as_ref().map_or(0, std::fs::Metadata::len);
            let changed = about.and_then(|m| m.modified().ok());
            found.push((entry.path(), changed, size));
        }
    }
}

/// Where the lines of a text start, to find many places in it quickly.
struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn of(text: &'a str) -> Self {
        let after = text.match_indices('\n').map(|(i, _)| i + 1);
        Lines {
            text,
            starts: std::iter::once(0).chain(after).collect(),
        }
    }

    fn place(&self, byte: u32) -> Place {
        let byte = super::clamp_to_char_boundary(self.text, byte as usize);
        let line = self.starts.partition_point(|start| *start <= byte) - 1;
        let before = &self.text[self.starts[line]..byte];
        (line as u32, before.encode_utf16().count() as u32)
    }
}

fn items_of(text: &str) -> Vec<Item> {
    let (ast, _) = crate::compile_with_recovery(text);
    let lines = Lines::of(text);
    let mut items = Vec::new();
    let mut add = |name: &str, kind: u8, span: Span, within: String, of: (&str, &str)| {
        items.push(Item {
            name: name.to_owned(),
            kind,
            within,
            of_trait: of.0.to_owned(),
            of_type: of.1.to_owned(),
            is_impl: false,
            from: lines.place(span.start.0),
            to: lines.place(span.end.0),
        });
    };
    let none = ("", "");
    for f in &ast.functions {
        add(&f.name.name, 12, f.name.span, String::new(), none);
    }
    for f in &ast.extern_fns {
        add(&f.name.name, 12, f.name.span, String::new(), none);
    }
    for s in &ast.structs {
        add(&s.name.name, 23, s.name.span, String::new(), none);
    }
    for e in &ast.enums {
        add(&e.name.name, 10, e.name.span, String::new(), none);
    }
    for t in &ast.traits {
        add(&t.name.name, 11, t.name.span, String::new(), none);
        for m in &t.methods {
            add(&m.name.name, 6, m.name.span, t.name.name.clone(), none);
        }
    }
    for c in &ast.consts {
        add(&c.name.name, 14, c.name.span, String::new(), none);
    }
    for m in &ast.models {
        add(&m.name.name, 5, m.name.span, String::new(), none);
    }
    for i in &ast.impls {
        for m in &i.methods {
            let of = (i.trait_name.as_str(), i.type_name.as_str());
            add(&m.name.name, 6, m.name.span, i.type_name.clone(), of);
        }
    }
    for i in &ast.impls {
        let of = match i.trait_name.as_str() {
            "" => i.type_name.clone(),
            of_trait => format!("{of_trait} for {}", i.type_name),
        };
        let from = lines.place(i.span.start.0);
        items.push(Item {
            name: format!("impl {of}"),
            kind: 19,
            within: String::new(),
            of_trait: i.trait_name.clone(),
            of_type: i.type_name.clone(),
            is_impl: true,
            from,
            to: (from.0, from.1 + "impl".len() as u32),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPES: &str = "trait Area {\n    def area(self) -> f64\n}\nrecord Square { side: f64 }\nimpl Area for Square {\n    def area(self) -> f64 { self.side * self.side }\n}\nimpl Square {\n    def grow(self) -> Square { self }\n}\npub def largest_area() -> f64 { 0.0 }\n";

    fn open(files: &[(&str, &str)]) -> HashMap<String, String> {
        let pair = |(uri, text): &(&str, &str)| ((*uri).to_owned(), (*text).to_owned());
        files.iter().map(pair).collect()
    }

    #[test]
    fn a_name_is_found_by_some_of_its_letters_and_the_best_comes_first() {
        let open = open(&[
            ("a", SHAPES),
            ("b", "def area() -> i64 { 0 }\ndef other() { }\n"),
        ]);
        let mut all = Workspace::default();
        let mut names = |wanted| {
            let found = all.search(wanted, &open);
            found
                .iter()
                .map(|(_, i)| i.name.clone())
                .collect::<Vec<_>>()
        };
        // The names that are the same but for the size of a letter, then the longer one.
        assert_eq!(names("Area").len(), 5);
        assert_eq!(names("Area")[4], "largest_area");
        assert_eq!(names("lgar"), ["largest_area"]);
        assert_eq!(names("squ"), ["Square"]);
        assert_eq!(names("xyz"), Vec::<String>::new());
    }

    #[test]
    fn a_trait_leads_to_its_impls() {
        let other = "record Round { r: f64 }\nimpl Area for Round {\n    def area(self) -> f64 { self.r }\n}\n";
        let open = open(&[("a", SHAPES), ("b", other)]);
        let mut all = Workspace::default();
        let mut of = |name| {
            let found = all.implementations(name, &open);
            let shown = |(uri, i): &(String, Item)| format!("{uri}:{} {}", i.from.0, i.name);
            found.iter().map(shown).collect::<Vec<_>>()
        };
        assert_eq!(
            of("Area"),
            ["a:4 impl Area for Square", "b:1 impl Area for Round"]
        );
        assert_eq!(of("area"), ["a:5 area", "b:2 area"]);
        assert_eq!(
            of("Square"),
            ["a:4 impl Area for Square", "a:7 impl Square"]
        );
        assert_eq!(of("largest_area"), Vec::<String>::new());
    }
}
