//! The developer commands: `iris new` (every template builds and passes its
//! own tests), `iris check`, `iris bug-report`, `iris doctor`, and help that
//! is generated from the command definitions.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn iris() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_iris"));
    c.env_remove("IRIS_FORCE_INTERP").env_remove("IRIS_DEBUG");
    c
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("iris_dev_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn new_project(dir: &Path, template: &str, name: &str) -> PathBuf {
    let o = iris()
        .current_dir(dir)
        .args(["new", template, name])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "iris new {template} failed:\n{}",
        text(&o)
    );
    dir.join(name)
}

fn checks_and_tests(project: &Path, test_target: Option<&str>) {
    let o = iris().current_dir(project).arg("check").output().unwrap();
    assert!(
        o.status.success(),
        "iris check failed in {}:\n{}",
        project.display(),
        text(&o)
    );
    assert!(text(&o).contains("no errors"), "{}", text(&o));
    if let Some(file) = test_target {
        let o = iris()
            .current_dir(project)
            .args(["test", file])
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "iris test failed in {}:\n{}",
            project.display(),
            text(&o)
        );
    }
}

fn runs_on_both_backends(project: &Path, expected: &str) {
    for interp in [false, true] {
        let mut c = iris();
        c.current_dir(project).args(["--emit", "eval", "main.iris"]);
        if interp {
            c.env("IRIS_FORCE_INTERP", "1");
        }
        let o = c.output().unwrap();
        assert!(
            o.status.success(),
            "main.iris ({}) failed:\n{}",
            if interp { "interpreter" } else { "native" },
            text(&o)
        );
        assert!(
            text(&o).contains(expected),
            "main.iris ({}) printed:\n{}",
            if interp { "interpreter" } else { "native" },
            text(&o)
        );
    }
}

#[test]
fn every_template_checks_and_passes_its_tests() {
    let dir = scratch("new");
    let app = new_project(&dir, "app", "hello");
    checks_and_tests(&app, Some("main.iris"));
    runs_on_both_backends(&app, "count 3, total 16, largest 9");

    let cli = new_project(&dir, "cli", "greeter");
    checks_and_tests(&cli, Some("main.iris"));
    runs_on_both_backends(&cli, "hello, world");

    let server = new_project(&dir, "server", "echo_service");
    checks_and_tests(&server, Some("main.iris"));

    let ros2 = new_project(&dir, "ros2", "rover");
    checks_and_tests(&ros2, Some("main.iris"));

    let ui_app = new_project(&dir, "ui", "desk_app");
    checks_and_tests(&ui_app, Some("main.iris"));

    let controller = new_project(&dir, "controller", "cart");
    checks_and_tests(&controller, None);
    let o = iris()
        .current_dir(&controller)
        .args(["--emit", "eval", "reference.iris"])
        .output()
        .unwrap();
    assert!(
        o.status.success() && text(&o).contains("reference controller derived"),
        "{}",
        text(&o)
    );

    // `iris new NAME` is the app template; a bad name or an existing
    // directory is refused.
    let o = iris()
        .current_dir(&dir)
        .args(["new", "plain"])
        .output()
        .unwrap();
    assert!(
        o.status.success() && dir.join("plain").join("main.iris").exists(),
        "{}",
        text(&o)
    );
    let o = iris()
        .current_dir(&dir)
        .args(["new", "app", "plain"])
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("already exists"),
        "{}",
        text(&o)
    );
    let o = iris()
        .current_dir(&dir)
        .args(["new", "app", "9lives"])
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("not a valid project name"),
        "{}",
        text(&o)
    );
    let o = iris()
        .current_dir(&dir)
        .args(["new", "website", "site"])
        .output()
        .unwrap();
    assert!(
        !o.status.success() && text(&o).contains("no template `website`"),
        "{}",
        text(&o)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn check_reports_every_error_and_sets_the_exit_code() {
    let dir = scratch("check");
    std::fs::write(dir.join("good.iris"), "def main() -> i64 { 0 }\n").unwrap();
    std::fs::write(
        dir.join("bad.iris"),
        "def a() -> i64 { pritnln(\"x\"); 0 }\ndef b() -> i64 { totl }\ndef main() -> i64 { 0 }\n",
    )
    .unwrap();
    let o = iris()
        .args(["check"])
        .arg(dir.join("good.iris"))
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    let o = iris().args(["check"]).arg(&dir).output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let out = text(&o);
    // Both functions' errors, not only the first.
    assert!(
        out.contains("cannot find `pritnln`") && out.contains("cannot find `totl`"),
        "{out}"
    );
    assert!(out.contains("checked 2 files"), "{out}");
    let o = iris()
        .args(["check", "--error-format", "json"])
        .arg(dir.join("bad.iris"))
        .output()
        .unwrap();
    let json_lines = String::from_utf8_lossy(&o.stderr)
        .lines()
        .filter(|l| l.starts_with('{'))
        .count();
    assert_eq!(json_lines, 2, "{}", text(&o));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug_report_collects_the_program_and_the_compiler_output() {
    let dir = scratch("bug");
    std::fs::write(dir.join("helper.iris"), "pub def two() -> i64 { 2 }\n").unwrap();
    std::fs::write(
        dir.join("main.iris"),
        "bring \"helper.iris\"\ndef main() -> i64 { two() + undefined_thing }\n",
    )
    .unwrap();
    let out_dir = dir.join("report");
    let o = iris()
        .current_dir(&dir)
        .args(["bug-report", "main.iris", "-o"])
        .arg(&out_dir)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(&o));
    for f in [
        "REPORT.md",
        "compile.txt",
        "environment.txt",
        "source/main.iris",
        "source/helper.iris",
    ] {
        assert!(out_dir.join(f).exists(), "missing {f}");
    }
    let report = std::fs::read_to_string(out_dir.join("REPORT.md")).unwrap();
    assert!(report.contains("cannot find `undefined_thing`"), "{report}");
    // The report is made to be shared: it does not name the user's folder.
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Ok(home) = home.as_deref().map(|h| h.trim_end_matches(['/', '\\'])) {
        for f in ["REPORT.md", "compile.txt", "environment.txt"] {
            let shared = std::fs::read_to_string(out_dir.join(f)).unwrap();
            assert!(home.len() < 2 || !shared.contains(home), "{f}:\n{shared}");
        }
    }
    assert!(report.contains("contains your source code"), "{report}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_runs_end_to_end() {
    let o = iris().arg("doctor").output().unwrap();
    let out = text(&o);
    assert!(
        out.contains("IRIS ") && out.contains("native build") && out.contains("interpreter"),
        "{out}"
    );
}

#[test]
fn help_lists_every_command_and_each_command_has_its_own() {
    let o = iris().arg("--help").output().unwrap();
    let out = text(&o);
    for cmd in [
        "run",
        "test",
        "check",
        "watch",
        "doctor",
        "new",
        "bug-report",
        "evolve-live",
        "evolve-serve",
        "explain",
    ] {
        assert!(
            out.contains(cmd),
            "`iris --help` does not list `{cmd}`:\n{out}"
        );
    }
    let o = iris().args(["watch", "--help"]).output().unwrap();
    assert!(
        o.status.success() && text(&o).contains("--test"),
        "{}",
        text(&o)
    );
    let o = iris()
        .args(["frobnicate.iris", "--no-such-flag"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2), "{}", text(&o));
}

#[test]
fn completions_generates_scripts_for_all_shells() {
    for (shell, marker) in [
        ("bash", "complete -o default -F _iris_completions iris"),
        ("zsh", "#compdef iris"),
        ("fish", "complete -c iris"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        let o = iris().args(["completions", shell]).output().unwrap();
        assert!(
            o.status.success(),
            "iris completions {shell} failed:\n{}",
            text(&o)
        );
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(out.contains(marker), "{shell} missing `{marker}`:\n{out}");
        assert!(out.contains("doctor"), "{shell} missing `doctor`");
    }
}

#[test]
fn no_command_replaces_the_file_it_reads() {
    let dir = scratch("own_source");
    let source = "def main() -> i64 {\n    0\n}\n";
    let file = dir.join("app.iris");
    std::fs::write(&file, source).unwrap();
    std::fs::create_dir(dir.join("sub")).unwrap();
    let other_name = PathBuf::from("sub").join("..").join("app.iris");
    for args in [
        &["build", "app.iris", "-o"][..],
        &["--emit", "ir", "app.iris", "-o"],
        &["docs", "app.iris", "-o"],
        &["bindgen", "app.iris", "-o"],
    ] {
        let out = iris()
            .current_dir(&dir)
            .args(args)
            .arg(&other_name)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {}", text(&out));
        assert!(text(&out).contains("is the source file"), "{}", text(&out));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), source);
    }
    // A program gets a name that the system can start, and the message has it.
    let out = iris()
        .current_dir(&dir)
        .args(["build", "app.iris", "-o", "tool"])
        .output()
        .unwrap();
    let made = format!("tool{}", std::env::consts::EXE_SUFFIX);
    assert!(text(&out).trim_end().ends_with(&made), "{}", text(&out));
    assert!(dir.join(made).is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_that_cannot_be_read_is_named() {
    let dir = scratch("unreadable");
    std::fs::write(
        dir.join("latin.iris"),
        b"def main() -> i64 { 0 } // caf\xe9\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("app.iris"),
        "bring \"latin.iris\"\ndef main() -> i64 { 0 }\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("folder")).unwrap();
    for args in [
        &["run", "none.iris"][..],
        &["build", "none.iris"],
        &["check", "none.iris"],
        &["profile", "none.iris"],
        &["bench", "none.iris"],
        &["bundle", "none.iris"],
        &["--emit", "ir", "none.iris"],
        &["embedded", "none.iris", "--target", "esp32"],
        &["run", "latin.iris"],
        &["run", "app.iris"],
        &["run", "folder"],
    ] {
        let o = iris().current_dir(&dir).args(args).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", text(&o));
        let name = match args {
            ["run", "app.iris"] => "latin.iris",
            ["run", "folder"] => "`folder` is a folder",
            _ => args.iter().find(|a| a.ends_with(".iris")).unwrap(),
        };
        assert!(text(&o).contains(name), "{args:?}: {}", text(&o));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `iris .. | head`: once nobody reads its output, `iris` ends without a word.
#[test]
fn a_reader_that_leaves_is_not_an_error() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;
    let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("repl")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run iris");
    iris.stdin
        .take()
        .unwrap()
        .write_all(b"for i in 0..30000 { println(i) }\n")
        .unwrap();
    let mut first = String::new();
    BufReader::new(iris.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert_eq!(first.trim(), "0");
    let mut errors = String::new();
    iris.stderr
        .take()
        .unwrap()
        .read_to_string(&mut errors)
        .unwrap();
    assert_eq!(iris.wait().unwrap().code(), Some(141), "{errors}");
    assert!(!errors.contains("panicked"), "{errors}");
    assert!(!errors.contains("failed printing"), "{errors}");
}

/// Issue #52 requires process isolation, even though all tests in one file
/// share an executable. A failing test prints its executable path so the
/// check does not depend on machine speed or a particular compiler tool.
#[test]
fn one_test_binary_per_file_with_isolated_children() {
    let dir = scratch("test_file");
    let file = dir.join("suite.iris");
    std::fs::write(
        &file,
        r#"
var state: i64 = 0
def main() -> i64 { 0 }
def test_write() -> i64 { state = 9; 0 }
def test_read() -> bool { state == 0 }
def test_false() -> bool { false }
def test_status() -> i32 { 7 to i32 }
def test_args() -> i64 { assert(list_len(args()) == 1); main() }
def test_panic() { assert(false, "stopped") }
def test_exit() -> i64 { exit_code(17); 0 }
def test_timeout() -> i64 { loop { }; 0 }
def test_after() -> result<unit, str> { ok(()) }
def test_after_error() -> result<unit, str> { err("broken") }
def test_path_first() -> i64 { println("binary=" + args()[0]); 11 }
def test_path_second() -> i64 { println("binary=" + args()[0]); 12 }
"#,
    )
    .unwrap();
    let run = |filter: &[&str]| {
        iris()
            .current_dir(&dir)
            .env_remove("IRIS_PROGRAM_PATH")
            .env("IRIS_NATIVE_TIMEOUT", "3")
            .args(["test", "suite.iris", "--no-color"])
            .args(filter)
            .output()
            .unwrap()
    };
    let out = run(&[]);
    let report = text(&out);
    assert_eq!(out.status.code(), Some(1), "{report}");
    for (name, expected) in [
        ("write", "PASS"),
        ("read", "PASS"),
        ("args", "PASS"),
        ("false", "returned false"),
        ("status", "returned 7"),
        ("panic", "PANIC"),
        ("exit", "exited with 17"),
        ("timeout", "timed out"),
        ("after", "PASS"),
        ("after_error", "FAIL"),
    ] {
        assert!(
            report
                .lines()
                .any(|l| l.contains(&format!("test_{name} ")) && l.contains(expected)),
            "{report}"
        );
    }
    assert!(report.contains("error: broken"), "{report}");
    let paths: Vec<_> = report
        .lines()
        .filter_map(|line| line.split_once("binary=").map(|(_, p)| p))
        .collect();
    assert_eq!(paths.len(), 2, "{report}");
    assert_eq!(paths[0], paths[1], "{report}");
    let exact = run(&["--exact", "test_after"]);
    assert!(
        exact.status.success() && text(&exact).contains("1 passed"),
        "{}",
        text(&exact)
    );
    let partial = run(&["--filter", "after"]);
    assert_eq!(partial.status.code(), Some(1));
    assert!(
        text(&partial).contains("1 passed; 1 failed"),
        "{}",
        text(&partial)
    );
    let _ = std::fs::remove_dir_all(dir);
}
