//! `iris test` — test runner for IRIS programs.
//!
//! Discovers all zero-argument functions whose names begin with `test_`
//! in a given `.iris` file (or every `*.iris` file in the current directory),
//! runs them through the native LLVM pipeline, and reports PASS / FAIL / PANIC with
//! timing and a summary line.
//!
//! Exit code: 0 if all tests pass, 1 if any fail or panic, 2 for I/O errors.
//!
//! Usage:
//!   `iris test [file.iris] [--filter <substr> | --exact <name>] [--no-color]`

use crate::codegen::build::NativeTests;
use std::path::{Path, PathBuf};
use std::time::Instant;

// ── ANSI helpers ──────────────────────────────────────────────────────────────

const BOLD: &str = "\x1b[1m";
const GREEN: &str = "\x1b[1;32m";
const RED: &str = "\x1b[1;31m";
const YELLOW: &str = "\x1b[1;33m";
const CYAN: &str = "\x1b[1;36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

fn strip(s: &str) -> String {
    // Remove ANSI escapes for --no-color mode.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // skip until 'm'
            for ch in chars.by_ref() {
                if ch == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ── Outcome ───────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum Outcome {
    Pass {
        elapsed_ms: f64,
    },
    Fail {
        reason: String,
        elapsed_ms: f64,
    },
    Panic {
        msg: String,
        elapsed_ms: f64,
    },
    #[allow(dead_code)]
    Ignored,
}

// ── Run a single test function ────────────────────────────────────────────────

fn run_one(program: &NativeTests, index: usize) -> Outcome {
    let t0 = Instant::now();
    let result = program.run(index);
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    match result {
        Ok(output) => {
            if output.status.success() {
                Outcome::Pass { elapsed_ms }
            } else if let Some(msg) = panic_message(&output) {
                Outcome::Panic { msg, elapsed_ms }
            } else {
                Outcome::Fail {
                    reason: failure_reason(&output),
                    elapsed_ms,
                }
            }
        }
        Err(e) => Outcome::Fail {
            reason: format!("{}", e),
            elapsed_ms,
        },
    }
}

fn panic_message(output: &std::process::Output) -> Option<String> {
    let stdout = normalized_output(&output.stdout);
    let stderr = normalized_output(&output.stderr);
    let combined = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    // A runtime error -- a panic, a failed assert, an index out of bounds,
    // an overflow -- exits with 101 and reports `error[E04xx]: ...`.
    let runtime_error = output.status.code() == Some(101)
        || crate::codegen::build::split_runtime_report(&stderr).is_some();
    if runtime_error || combined.to_ascii_lowercase().contains("panic") {
        Some(combined)
    } else {
        None
    }
}

fn failure_reason(output: &std::process::Output) -> String {
    let stdout = normalized_output(&output.stdout);
    let stderr = normalized_output(&output.stderr);
    let combined = [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !combined.is_empty() {
        format!("returned {}", combined)
    } else {
        format!(
            "native test process exited with {}",
            output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".to_owned())
        )
    }
}

fn normalized_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

// ── Test a single file ────────────────────────────────────────────────────────

struct FileResult {
    #[allow(dead_code)]
    path: PathBuf,
    results: Vec<(String, Outcome)>,
}

#[derive(Debug, PartialEq, Eq)]
struct CompileFailExpectation {
    message: Option<String>,
}

fn compile_fail_expectation(source: &str) -> Option<CompileFailExpectation> {
    let mut enabled = false;
    let mut message = None;
    for line in source.lines().take(32) {
        let Some(directive) = line.trim().strip_prefix("// iris-test:") else {
            continue;
        };
        let directive = directive.trim();
        if directive == "compile-fail" {
            enabled = true;
        } else if let Some(expected) = directive.strip_prefix("error=") {
            message = Some(expected.trim().to_owned());
        }
    }
    enabled.then_some(CompileFailExpectation { message })
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    #[cfg(windows)]
    fn exit_status(code: i32) -> std::process::ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code as u32)
    }

    #[test]
    fn exact_selection_does_not_run_siblings() {
        assert!(TestFilter::Contains("test_ok").matches("test_ok_more"));
        assert!(TestFilter::Exact("test_ok").matches("test_ok"));
        assert!(!TestFilter::Exact("test_ok").matches("test_ok_more"));
    }

    #[test]
    fn failure_reason_prefers_captured_output() {
        let output = std::process::Output {
            status: exit_status(1),
            stdout: b"42\n".to_vec(),
            stderr: Vec::new(),
        };
        assert_eq!(failure_reason(&output), "returned 42");
    }

    #[test]
    fn panic_message_detects_runtime_panics() {
        let output = std::process::Output {
            status: exit_status(1),
            stdout: Vec::new(),
            stderr: b"panic: boom".to_vec(),
        };
        assert_eq!(panic_message(&output), Some("panic: boom".to_owned()));
    }

    #[test]
    fn panic_message_detects_runtime_errors() {
        let output = std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: Vec::new(),
            stderr: b"error[E0403]: index 5 is out of bounds for length 3
 --> t.iris:4:5
"
            .to_vec(),
        };
        let msg = panic_message(&output).expect("a runtime error is a panic");
        assert!(msg.contains("E0403") && msg.contains("t.iris:4:5"), "{msg}");
    }

    #[test]
    fn native_test_wrapper_passes_zero_return() {
        let module = crate::compile_to_module("def test_ok() -> i64 { 0 }", "test_mod").unwrap();
        let output = NativeTests::build(&module, &["test_ok".into()])
            .unwrap()
            .run(0)
            .expect("native test wrapper should run");
        if !output.status.success() {
            panic!(
                "expected pass status, but got exit: {:?}\nstdout: {}\nstderr: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn native_test_wrapper_coexists_with_source_main() {
        let source = r#"
            def test_ok() -> i64 { return 0 }
            def main() -> i64 { return test_ok() }
        "#;
        let module = crate::compile_to_module(source, "test_mod").unwrap();
        let output = NativeTests::build(&module, &["test_ok".into()])
            .unwrap()
            .run(0)
            .expect("native test wrapper should preserve the source main");
        assert!(
            output.status.success(),
            "source main collided with test wrapper:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn native_test_wrapper_reports_nonzero_return() {
        let module = crate::compile_to_module("def test_fail() -> i64 { 7 }", "test_mod").unwrap();
        let output = NativeTests::build(&module, &["test_fail".into()])
            .unwrap()
            .run(0)
            .expect("native test wrapper should run");
        assert!(!output.status.success(), "expected failing status");
        assert_eq!(normalized_output(&output.stdout), "7");
    }

    #[test]
    fn parses_compile_fail_directives() {
        let expectation = compile_fail_expectation(
            "// iris-test: compile-fail\n// iris-test: error=borrow error\ndef main() -> i64 { 0 }",
        );
        assert_eq!(
            expectation,
            Some(CompileFailExpectation {
                message: Some("borrow error".to_owned()),
            })
        );
        assert_eq!(compile_fail_expectation("def main() -> i64 { 0 }"), None);
    }

    #[test]
    fn color_requires_terminal_and_no_opt_out() {
        use std::ffi::OsStr;
        assert!(should_use_color(false, true, None));
        assert!(should_use_color(false, true, Some(OsStr::new(""))));
        assert!(!should_use_color(true, true, None));
        assert!(!should_use_color(false, false, None));
        assert!(!should_use_color(false, true, Some(OsStr::new("1"))));
        assert!(!should_use_color(false, true, Some(OsStr::new("0"))));
    }
}

fn should_use_color(
    no_color_flag: bool,
    stderr_is_terminal: bool,
    no_color_env: Option<&std::ffi::OsStr>,
) -> bool {
    !no_color_flag && stderr_is_terminal && no_color_env.is_none_or(|v| v.is_empty())
}

/// Selection for a test command. Editors need an unambiguous function name.
#[derive(Debug, Clone, Copy)]
pub enum TestFilter<'a> {
    Contains(&'a str),
    Exact(&'a str),
}

impl TestFilter<'_> {
    fn matches(self, name: &str) -> bool {
        match self {
            Self::Contains(text) => name.contains(text),
            Self::Exact(text) => name == text,
        }
    }
}

fn test_file(path: &Path, filter: Option<TestFilter<'_>>) -> Result<FileResult, String> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
    let compile_fail = compile_fail_expectation(&source);
    let compile_started = Instant::now();

    // Compile with bring resolution.
    let module = match crate::compile_program_to_module(path, None) {
        Ok(module) => {
            if compile_fail.is_some() {
                return Ok(FileResult {
                    path: path.to_path_buf(),
                    results: vec![(
                        "compile_fail".to_owned(),
                        Outcome::Fail {
                            reason: "expected compilation to fail, but it succeeded".to_owned(),
                            elapsed_ms: compile_started.elapsed().as_secs_f64() * 1000.0,
                        },
                    )],
                });
            }
            module
        }
        Err(error) => {
            let Some(expectation) = compile_fail else {
                return Err(format!(
                    "{} does not compile\n{}",
                    path.display(),
                    crate::diagnostics::render_error_with_file(
                        &source,
                        &error,
                        &path.display().to_string()
                    )
                    .trim_end()
                ));
            };
            if filter
                .map(|value| !value.matches("compile_fail"))
                .unwrap_or(false)
            {
                return Ok(FileResult {
                    path: path.to_path_buf(),
                    results: Vec::new(),
                });
            }
            let diagnostic = format!("{}", error);
            let outcome = if expectation
                .message
                .as_ref()
                .map(|expected| diagnostic.contains(expected))
                .unwrap_or(true)
            {
                Outcome::Pass {
                    elapsed_ms: compile_started.elapsed().as_secs_f64() * 1000.0,
                }
            } else {
                Outcome::Fail {
                    reason: format!(
                        "compilation failed with the wrong diagnostic; expected `{}`, got `{}`",
                        expectation.message.unwrap_or_default(),
                        diagnostic
                    ),
                    elapsed_ms: compile_started.elapsed().as_secs_f64() * 1000.0,
                }
            };
            return Ok(FileResult {
                path: path.to_path_buf(),
                results: vec![("compile_fail".to_owned(), outcome)],
            });
        }
    };

    // Collect test functions: zero-arg, name starts with "test_".
    let test_fns: Vec<String> = module
        .functions()
        .iter()
        .filter(|f| f.name.starts_with("test_") && f.params.is_empty())
        .filter(|f| filter.map(|s| s.matches(&f.name)).unwrap_or(true))
        .map(|f| f.name.clone())
        .collect();

    let mut results = Vec::new();
    // `@test` means nothing to IRIS. Such a function was passed over without a word.
    for f in module.functions() {
        let marked = f.attrs.iter().any(|a| a == "test") && !f.name.starts_with("test_");
        if marked && filter.is_none_or(|s| s.matches(&f.name)) {
            let reason = "not run: a test is a function without parameters whose name begins with \
                          `test_`, and `@test` is not needed";
            let outcome = Outcome::Fail {
                reason: reason.to_owned(),
                elapsed_ms: 0.0,
            };
            results.push((f.name.clone(), outcome));
        }
    }
    if !test_fns.is_empty() {
        let program = NativeTests::build(&module, &test_fns);
        for (index, name) in test_fns.into_iter().enumerate() {
            let outcome = match &program {
                Ok(program) => run_one(program, index),
                Err(error) => Outcome::Fail {
                    reason: error.to_string(),
                    elapsed_ms: 0.0,
                },
            };
            results.push((name, outcome));
        }
    }

    Ok(FileResult {
        path: path.to_path_buf(),
        results,
    })
}

// ── Main entry point ──────────────────────────────────────────────────────────

/// Entry point for `iris test [file.iris] [--filter <s>] [--no-color]`.
pub fn run_test_command(
    _args: &[String],
    file: Option<PathBuf>,
    filter: Option<String>,
    no_color: bool,
) -> Result<(), String> {
    run_filtered_tests(file, filter.as_deref().map(TestFilter::Contains), no_color)
}

/// Run tests selected by substring or by exact name.
pub fn run_filtered_tests(
    file: Option<PathBuf>,
    filter: Option<TestFilter<'_>>,
    no_color: bool,
) -> Result<(), String> {
    let color = should_use_color(
        no_color,
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
        std::env::var_os("NO_COLOR").as_deref(),
    );

    let mut paths: Vec<PathBuf> = vec![];
    if let Some(f) = &file {
        if f.is_dir() {
            for entry in std::fs::read_dir(f).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("iris") {
                    paths.push(p);
                }
            }
            paths.sort();
        } else {
            paths.push(f.clone());
        }
    } else {
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        for entry in std::fs::read_dir(&cwd).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("iris") {
                paths.push(p);
            }
        }
        paths.sort();
    }

    if paths.is_empty() {
        eprintln!("no .iris files found");
        return Err("no .iris files found".into());
    }

    let c = |s: &str| -> String {
        if color {
            s.to_owned()
        } else {
            strip(s)
        }
    };

    let mut total_pass = 0usize;
    let mut total_fail = 0usize;
    let mut total_panic = 0usize;
    let mut total_ignored = 0usize;

    for path in &paths {
        // Print file header.
        eprintln!(
            "\n{}running tests in {}{}{}\n",
            c(CYAN),
            c(BOLD),
            path.display(),
            c(RESET)
        );

        let file_result = match test_file(path, filter) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("{}error:{} {}", c(RED), c(RESET), e);
                total_fail += 1;
                continue;
            }
        };

        if file_result.results.is_empty() {
            eprintln!("{}  (no test_ functions found){}", c(DIM), c(RESET));
            continue;
        }

        for (name, outcome) in &file_result.results {
            let (status, detail, ms) = match outcome {
                Outcome::Pass { elapsed_ms } => (
                    format!("{}PASS{}", c(GREEN), c(RESET)),
                    String::new(),
                    *elapsed_ms,
                ),
                Outcome::Fail { reason, elapsed_ms } => (
                    format!("{}FAIL{}", c(RED), c(RESET)),
                    format!(" — {}", reason),
                    *elapsed_ms,
                ),
                Outcome::Panic { msg, elapsed_ms } => (
                    format!("{}PANIC{}", c(RED), c(RESET)),
                    format!(" — {}", msg),
                    *elapsed_ms,
                ),
                Outcome::Ignored => (format!("{}skip{}", c(YELLOW), c(RESET)), String::new(), 0.0),
            };
            eprintln!(
                "  {}test {}{} ... {} {}({:.2}ms){}{}",
                c(DIM),
                c(RESET),
                name,
                status,
                c(DIM),
                ms,
                c(RESET),
                detail,
            );
            match outcome {
                Outcome::Pass { .. } => total_pass += 1,
                Outcome::Fail { .. } => total_fail += 1,
                Outcome::Panic { .. } => total_panic += 1,
                Outcome::Ignored => total_ignored += 1,
            }
        }
    }

    // Summary line.
    let total = total_pass + total_fail + total_panic + total_ignored;
    if total == 0 {
        if let Some(TestFilter::Exact(name)) = filter {
            return Err(format!("no zero-argument test named '{name}'"));
        }
    }
    let failed = total_fail + total_panic;
    eprintln!();
    if failed == 0 {
        eprintln!(
            "{}test result: ok.{} {} passed; {} failed; {} ignored",
            c(GREEN),
            c(RESET),
            total_pass,
            0,
            total_ignored
        );
        Ok(())
    } else {
        eprintln!(
            "{}test result: FAILED.{} {} passed; {} failed; {} panicked; {} ignored",
            c(RED),
            c(RESET),
            total_pass,
            total_fail,
            total_panic,
            total_ignored
        );
        Err(format!("{} test(s) failed", failed))
    }
}
