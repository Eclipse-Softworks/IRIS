//! The VS Code extension keeps lists of its own: snippets, the standard
//! modules, keywords. These tests compare them with this compiler, so the
//! editor cannot offer what the language no longer accepts.

use std::collections::BTreeMap;
use std::process::Command;

use serde_json::Value;

const EXTENSION: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/vscode-iris");

fn json(file: &str) -> Value {
    let text = std::fs::read_to_string(format!("{EXTENSION}/{file}")).unwrap();
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{file}: {e}"))
}

fn snippets() -> BTreeMap<String, String> {
    let all = json("snippets/iris.json");
    let text = |body: &Value| match body {
        Value::Array(lines) => lines
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
        line => line.as_str().unwrap().to_owned(),
    };
    all.as_object()
        .unwrap()
        .iter()
        .map(|(name, snippet)| (name.clone(), text(&snippet["body"])))
        .collect()
}

/// The text a snippet leaves when each place keeps its default, taking choice
/// number `pick` where it offers several. Also says how many choices there are.
fn expand(body: &str, pick: usize) -> (String, usize) {
    fn read(
        chars: &[char],
        at: &mut usize,
        inside: bool,
        pick: usize,
        most: &mut usize,
        seen: &mut BTreeMap<u32, String>,
    ) -> String {
        let mut out = String::new();
        while *at < chars.len() {
            let c = chars[*at];
            *at += 1;
            match c {
                '\\' if matches!(chars.get(*at), Some('$' | '}' | '\\')) => {
                    out.push(chars[*at]);
                    *at += 1;
                }
                '}' if inside => return out,
                '$' => {
                    let braces = chars.get(*at) == Some(&'{');
                    let mut end = *at + usize::from(braces);
                    let first = end;
                    while chars.get(end).is_some_and(char::is_ascii_digit) {
                        end += 1;
                    }
                    if end == first {
                        out.push('$');
                        continue;
                    }
                    let id = chars[first..end]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .unwrap();
                    *at = end;
                    if braces {
                        let kind = chars[end];
                        *at += 1;
                        let text = match kind {
                            ':' => read(chars, at, true, pick, most, seen),
                            '|' => {
                                let close = (*at..).find(|&i| chars[i] == '|').unwrap();
                                let list = chars[*at..close].iter().collect::<String>();
                                *at = close + 2;
                                let options: Vec<&str> = list.split(',').collect();
                                *most = options.len().max(*most);
                                options[pick % options.len()].to_owned()
                            }
                            _ => seen.get(&id).cloned().unwrap_or_default(),
                        };
                        seen.entry(id).or_insert(text);
                    }
                    out.push_str(seen.get(&id).map_or("", String::as_str));
                }
                c => out.push(c),
            }
        }
        out
    }
    let chars: Vec<char> = body.chars().collect();
    let (mut at, mut most) = (0, 1);
    let text = read(
        &chars,
        &mut at,
        false,
        pick,
        &mut most,
        &mut BTreeMap::new(),
    );
    (text, most)
}

/// Whether a line begins something that stands outside functions.
fn outside_functions(line: &str) -> bool {
    [
        "@",
        "#",
        "///",
        "pub ",
        "const ",
        "def ",
        "async def ",
        "record ",
        "copy ",
        "choice ",
        "trait ",
        "impl ",
        "extern ",
        "type ",
        "defmacro ",
        "mod ",
        "model ",
    ]
    .iter()
    .any(|start| line.starts_with(start))
}

#[test]
fn every_snippet_compiles_as_inserted() {
    let uses = json("test/snippet-uses.json");
    let snippets = snippets();
    for name in uses.as_object().unwrap().keys() {
        assert!(snippets.contains_key(name), "no snippet named {name}");
    }
    let dir = std::env::temp_dir().join(format!("iris-snippets-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut names = BTreeMap::new();
    for (name, body) in &snippets {
        let given = |part: &str| uses[name][part].as_str().unwrap_or_default();
        let (_, choices) = expand(body, 0);
        for pick in 0..choices {
            let (text, _) = expand(body, pick);
            let first = text.lines().find(|line| {
                let plain = line.starts_with("//") && !line.starts_with("///");
                !line.trim().is_empty() && !line.starts_with("bring ") && !plain
            });
            let program = if text.contains("def main") {
                text
            } else if first.is_none_or(outside_functions) {
                // Something for a comment to describe, and a program around it.
                let (file, end) = (given("file"), "def last() {}\ndef main() -> i64 { 0 }");
                format!("{file}\n{text}\n{end}\n")
            } else {
                let (file, main) = (given("file"), given("main"));
                format!("{file}\ndef main() -> i64 {{\n{main}\n{text}\n0\n}}\n")
            };
            let file = format!("s{}.iris", names.len());
            std::fs::write(dir.join(&file), program).unwrap();
            names.insert(file, name);
        }
    }
    let run = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("check")
        .current_dir(&dir)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let text = String::from_utf8_lossy(&run.stderr);
    let bad: Vec<_> = names
        .iter()
        .filter(|(file, _)| text.contains(file.as_str()))
        .map(|(file, name)| format!("{file} is {name:?}"))
        .collect();
    assert!(run.status.success(), "{}\n{text}", bad.join("\n"));
}

#[test]
fn the_bring_snippet_offers_every_standard_module() {
    let body = &snippets()["Bring stdlib"];
    let (_, count) = expand(body, 0);
    let mut offered: Vec<String> = (0..count).map(|i| expand(body, i).0).collect();
    let mut names: Vec<String> = iris::stdlib::STDLIB_MODULE_NAMES
        .iter()
        .map(|name| format!("bring std.{name}"))
        .collect();
    offered.sort();
    names.sort();
    assert_eq!(offered, names);
}
