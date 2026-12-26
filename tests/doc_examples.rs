//! The documents must describe what ships. In docs/stdlib-reference.md every
//! IRIS example type-checks and every function a module's list names exists; in
//! docs/BOOK.md every complete program runs.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

/// Every ```iris block, with the line its code starts on.
fn iris_blocks(text: &str) -> Vec<(usize, String)> {
    let mut blocks = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (index, line) in text.lines().enumerate() {
        match &mut open {
            Some(_) if line.starts_with("```") => blocks.extend(open.take()),
            Some((_, code)) => {
                code.push_str(line);
                code.push('\n');
            }
            None if line.starts_with("```iris") => open = Some((index + 2, String::new())),
            None => {}
        }
    }
    assert!(open.is_none(), "the last ```iris block is never closed");
    blocks
}

/// How far a line opens (or closes) brackets, outside strings and comments.
fn depth_change(line: &str) -> i32 {
    let (mut depth, mut in_text) = (0, false);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if in_text => {
                chars.next();
            }
            '"' => in_text = !in_text,
            _ if in_text => {}
            '/' if chars.peek() == Some(&'/') => break,
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// An example as a whole program: its statements go into a `main`.
fn as_program(code: &str) -> String {
    const ITEMS: [&str; 13] = [
        "bring ",
        "pub ",
        "def ",
        "async def ",
        "record ",
        "copy record ",
        "choice ",
        "trait ",
        "impl",
        "const ",
        "extern ",
        "type ",
        "defmacro ",
    ];
    if is_program(code) {
        return code.to_string();
    }
    let (mut items, mut body) = (String::new(), String::new());
    let (mut depth, mut in_item) = (0, false);
    for line in code.lines() {
        if depth == 0 {
            in_item = ITEMS.iter().any(|item| line.starts_with(item));
        }
        let part = if in_item { &mut items } else { &mut body };
        part.push_str(line);
        part.push('\n');
        depth += depth_change(line);
    }
    format!("{items}\ndef main() -> i64 {{\n{body}\n    0\n}}\n")
}

fn is_program(code: &str) -> bool {
    code.lines()
        .any(|l| l.trim_start_matches("pub ").starts_with("def main("))
}

/// Gives each of `programs` (line in the document, source) to `iris` and
/// returns what it says about those that fail.
fn failures(document: &str, programs: &[(usize, String)], iris: fn(&Path) -> Command) -> String {
    let name = document.replace(['/', '.'], "_");
    let dir = std::env::temp_dir().join(format!("iris_examples_{name}_{}", std::process::id()));
    let (next, failures) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((line, code)) = programs.get(index) else {
                    break;
                };
                // A folder for each: some examples write files.
                let folder = dir.join(format!("line_{line}"));
                std::fs::create_dir_all(&folder).expect("temporary folder");
                let file = folder.join("example.iris");
                std::fs::write(&file, code).expect("write the example");
                let out = iris(&file)
                    .current_dir(&folder)
                    .stdin(Stdio::null())
                    .output()
                    .expect("run iris");
                if !out.status.success() {
                    let report = String::from_utf8_lossy(&out.stderr).into_owned();
                    failures.lock().unwrap().push((*line, report));
                }
            });
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    let report: Vec<String> = failures
        .iter()
        .map(|(line, errors)| format!("{document}:{line}\n{errors}"))
        .collect();
    report.join("\n")
}

#[test]
fn every_reference_example_type_checks() {
    let document = "docs/stdlib-reference.md";
    let blocks: Vec<(usize, String)> = iris_blocks(&read(&root().join(document)))
        .into_iter()
        .map(|(line, code)| (line, as_program(&code)))
        .collect();
    assert!(blocks.len() > 40, "found only {} examples", blocks.len());
    let report = failures(document, &blocks, |file| {
        let mut check = Command::new(env!("CARGO_BIN_EXE_iris"));
        check.arg("check").arg(file);
        check
    });
    assert!(report.is_empty(), "{report}");
}

/// In the interpreter, which needs no linker. The programs that call the pins
/// of a board can only run there.
#[test]
fn every_program_in_the_book_runs() {
    let document = "docs/BOOK.md";
    let mut programs = iris_blocks(&read(&root().join(document)));
    programs.retain(|(_, code)| is_program(code) && !code.contains("iris_embedded_"));
    assert!(programs.len() > 60, "found only {}", programs.len());
    let report = failures(document, &programs, |file| {
        let mut run = Command::new(env!("CARGO_BIN_EXE_iris"));
        run.args(["--emit", "eval"]).arg(file);
        run.env("IRIS_FORCE_INTERP", "1");
        run
    });
    assert!(report.is_empty(), "{report}");
}

#[test]
fn every_listed_function_exists_and_none_is_left_out() {
    let text = read(&root().join("docs/stdlib-reference.md"));
    let (mut problems, mut lists) = (Vec::new(), 0);
    let mut module = String::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix("## ") {
            module = name.trim().to_string();
        }
        let source = root().join(format!("src/stdlib/{module}.iris"));
        // A list of signatures (`**Functions:**` followed by bullets) is not a list of names.
        if !(line.starts_with("**Functions:**") && line.contains('`') && source.exists()) {
            continue;
        }
        let mut list = line.to_string();
        while let Some(more) = lines.next_if(|l| !l.trim().is_empty()) {
            list.push(' ');
            list.push_str(more);
        }
        lists += 1;
        let listed: Vec<&str> = list.split('`').skip(1).step_by(2).collect();
        let source = read(&source);
        let real: Vec<&str> = source
            .lines()
            .filter_map(|l| l.strip_prefix("pub def "))
            .map(|l| l.split(['(', '[']).next().unwrap_or(l).trim())
            .collect();
        for name in &listed {
            if !real.contains(name) {
                problems.push(format!("std.{module} has no public function `{name}`"));
            }
        }
        for name in &real {
            if !listed.contains(name) {
                problems.push(format!("std.{module}: `{name}` is not in the reference"));
            }
        }
    }
    assert!(lists > 30, "found only {lists} function lists");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
