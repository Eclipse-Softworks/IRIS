//! Small programs and what they print or are refused with (tests/cases/*.txt).
//!
//! Each file covers one topic. A case is a title, its files and what is
//! expected of it:
//!
//! ```text
//! === a receiver is evaluated once
//! --- main.iris
//! def main() -> i64 { println(mk(1).look()); 0 }
//! --- prints
//! mk 1
//! 1
//! ```
//!
//! `--- prints` is everything the program writes, on both backends, with
//! `main`'s result left out when it is 0. `--- refused` is one line for each
//! error: `E0110 at 3:49: this argument is ...`. The whole output is
//! compared, so a missing `drop` or a branch run twice fails too. Every
//! program that runs is also checked for memory still allocated at exit.
//!
//! `--- stops` is for a program that ends early: what it writes to stdout,
//! then `exit 3`, then the runtime error if there is one, as `refused` shows
//! it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Default)]
struct Case {
    title: String,
    line: usize,
    files: Vec<(String, String)>,
    prints: Option<String>,
    refused: Option<String>,
    stops: Option<String>,
}

fn cases(text: &str) -> Vec<Case> {
    let mut all: Vec<Case> = Vec::new();
    let mut section = String::new();
    for (number, line) in text.lines().enumerate() {
        if let Some(title) = line.strip_prefix("=== ") {
            all.push(Case {
                title: title.trim().to_string(),
                line: number + 1,
                ..Case::default()
            });
            section.clear();
            continue;
        }
        let Some(case) = all.last_mut() else {
            continue;
        };
        if let Some(name) = line.strip_prefix("--- ") {
            section = name.trim().to_string();
            match section.as_str() {
                "prints" => case.prints = Some(String::new()),
                "refused" => case.refused = Some(String::new()),
                "stops" => case.stops = Some(String::new()),
                file => case.files.push((file.to_string(), String::new())),
            }
            continue;
        }
        let body = match section.as_str() {
            "" => continue,
            "prints" => case.prints.as_mut(),
            "refused" => case.refused.as_mut(),
            "stops" => case.stops.as_mut(),
            _ => case.files.last_mut().map(|(_, body)| body),
        };
        if let Some(body) = body {
            body.push_str(line);
            body.push('\n');
        }
    }
    all
}

fn iris(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_iris"));
    c.current_dir(dir)
        .env_remove("IRIS_DEBUG")
        .env_remove("IRIS_FORCE_INTERP");
    c
}

/// The lines to compare. A blank line that separates two cases is not output.
fn lines(text: &str) -> Vec<&str> {
    text.trim_end().lines().map(str::trim_end).collect()
}

/// What the program wrote, without the result of `main` when that is 0.
fn printed(out: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = lines(&text);
    if out.status.success() && lines.last() == Some(&"0") {
        lines.pop();
    }
    if !out.status.success() {
        let errors = String::from_utf8_lossy(&out.stderr).into_owned();
        return format!("{}\n{}\n{errors}", lines.join("\n"), out.status);
    }
    lines.join("\n")
}

/// What a program that ends early wrote, its exit code, and its errors.
fn stopped(out: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let mut shown: Vec<String> = lines(&stdout).iter().map(|l| l.to_string()).collect();
    shown.retain(|l| !l.is_empty());
    shown.push(match out.status.code() {
        Some(code) => format!("exit {code}"),
        None => out.status.to_string(),
    });
    let mut rest = stderr.lines().peekable();
    while let Some(line) = rest.next() {
        let Some((code, message)) = line
            .strip_prefix("error[")
            .and_then(|l| l.split_once("]: "))
        else {
            continue;
        };
        let place = rest
            .peek()
            .and_then(|l| l.trim_start().strip_prefix("--> "));
        let mut place = place.into_iter().flat_map(|p| p.rsplitn(3, ':'));
        let at = match (place.next(), place.next()) {
            (Some(column), Some(line)) => format!(" at {line}:{column}"),
            _ => String::new(),
        };
        shown.push(format!("{code}{at}: {message}"));
    }
    shown.join("\n")
}

/// `E0110 at 3:49: message` for each error `iris check` gives.
fn refusals(dir: &Path) -> String {
    let out = iris(dir)
        .args(["--emit", "ir", "--error-format", "json", "main.iris"])
        .output()
        .expect("iris runs");
    if out.status.success() {
        return "accepted".to_string();
    }
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let errors = stderr
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|d| d["level"].as_str() == Some("error"));
    let shown = errors.map(|d| {
        let mut spans = d["spans"].as_array().into_iter().flatten();
        let start = spans.find(|s| s["is_primary"].as_bool() == Some(true));
        let start = start.unwrap_or(&serde_json::Value::Null);
        let at = match (start["line_start"].as_u64(), start["column_start"].as_u64()) {
            (Some(line), Some(col)) => format!(" at {line}:{col}"),
            _ => String::new(),
        };
        let code = d["code"].as_str().unwrap_or("no code");
        let message = d["message"].as_str().unwrap_or("");
        format!("{code}{at}: {}", message.lines().next().unwrap_or(""))
    });
    let shown: Vec<String> = shown.collect();
    if shown.is_empty() {
        return format!("no diagnostic:\n{stderr}");
    }
    shown.join("\n")
}

fn problem(case: &Case, dir: &Path) -> Option<String> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    for (name, body) in &case.files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    if let Some(wanted) = &case.refused {
        let found = refusals(dir);
        return (lines(&found) != lines(wanted))
            .then(|| format!("refused with:\n{found}\nexpected:\n{wanted}"));
    }
    let wanted = case.prints.as_ref().or(case.stops.as_ref())?;
    let early = case.stops.is_some();
    for (backend, interpreted) in [("native", false), ("interpreter", true)] {
        let mut run = iris(dir);
        run.args(["--emit", "eval", "main.iris"]);
        match interpreted {
            true => run.env("IRIS_FORCE_INTERP", "1"),
            // What a program that stops still holds is not a leak.
            false if early => &mut run,
            false => run.env("IRIS_LEAK_CHECK", "1"),
        };
        let out = run.output().expect("iris runs");
        let found = if early { stopped(&out) } else { printed(&out) };
        if lines(&found) != lines(wanted) {
            return Some(format!("{backend} printed:\n{found}\nexpected:\n{wanted}"));
        }
    }
    None
}

#[test]
fn every_case_does_what_its_file_says() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cases");
    let only = std::env::var("IRIS_CASES").ok();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&root)
        .expect("tests/cases is readable")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .collect();
    files.sort();
    let mut all = Vec::new();
    for file in &files {
        let topic = file.file_stem().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(file).unwrap();
        let found = cases(&text);
        assert!(!found.is_empty(), "{topic}: no cases");
        for case in found {
            let expected = [&case.prints, &case.refused, &case.stops];
            assert!(
                expected.iter().filter(|e| e.is_some()).count() == 1,
                "{topic}:{}: `{}` needs `--- prints`, `--- refused` or `--- stops`",
                case.line,
                case.title
            );
            all.push((topic.clone(), case));
        }
    }
    if let Some(only) = only {
        all.retain(|(topic, case)| topic.contains(&only) || case.title.contains(&only));
    }
    let scratch = std::env::temp_dir().join(format!("iris-cases-{}", std::process::id()));
    let next = AtomicUsize::new(0);
    let wrong = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |n| n.get()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((topic, case)) = all.get(i) else {
                    break;
                };
                if let Some(what) = problem(case, &scratch.join(i.to_string())) {
                    let at = format!("tests/cases/{topic}.txt:{}: {}", case.line, case.title);
                    wrong.lock().unwrap().push(format!("{at}\n{what}"));
                }
            });
        }
    });
    let _ = std::fs::remove_dir_all(&scratch);
    let mut wrong = wrong.into_inner().unwrap();
    wrong.sort();
    assert!(
        wrong.is_empty(),
        "{} of {} cases are wrong:\n\n{}",
        wrong.len(),
        all.len(),
        wrong.join("\n\n")
    );
}

#[test]
fn a_case_file_is_read_as_written() {
    let text = "about this topic\n\n=== one\n--- lib.iris\npub const K: i64 = 1\n--- main.iris\n\
                def main() -> i64 { 0 }\n--- prints\na\n\nb\n=== two\n--- main.iris\nx\n--- refused\n\
                E0100 at 1:1: no\n";
    let found = cases(text);
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].title.as_str(), found[0].line), ("one", 3));
    assert_eq!(found[0].files.len(), 2);
    assert_eq!(found[0].files[0].1, "pub const K: i64 = 1\n");
    assert_eq!(found[0].prints.as_deref(), Some("a\n\nb\n"));
    assert_eq!(found[1].refused.as_deref(), Some("E0100 at 1:1: no\n"));
    assert_eq!(lines("a\r\n\nb\n\n"), ["a", "", "b"]);
}
