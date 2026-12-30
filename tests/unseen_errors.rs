//! An `err` does not disappear: `main` that returns one has failed, a `result` that nobody looks at
//! is pointed out (W0007), and `iris test` reports a test that gives one (known-issues #334).

use std::path::PathBuf;
use std::process::{Command, Output};

const SAVE: &str = "def save(works: bool) -> result<unit, str> {
    if works { ok(()) } else { err(\"disk full\") }
}
";

struct Program(PathBuf);

impl Program {
    fn new(source: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("iris_unseen_{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.iris"), source).unwrap();
        Program(dir)
    }

    fn iris(&self, args: &[&str], interpreted: bool) -> Output {
        let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"));
        iris.args(args)
            .current_dir(&self.0)
            .env_remove("IRIS_FORCE_INTERP");
        if interpreted {
            iris.env("IRIS_FORCE_INTERP", "1");
        }
        iris.output().expect("run iris")
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace("\r\n", "\n")
}

/// The exit status, standard output and standard error.
fn said(out: &Output) -> (i32, String, String) {
    let status = out.status.code().unwrap_or(-1);
    (status, text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_main_that_gives_an_err_has_failed() {
    let cases = [
        (format!("{SAVE}def main() -> result<unit, str> {{\n    println(\"start\")\n    save(false)?\n    ok(())\n}}\n"), "error: disk full\n"),
        ("choice Why { Full(str), Locked }\ndef main() -> result<i64, Why> {\n    println(\"start\")\n    err(Why.Full(\"disk\"))\n}\n".to_owned(), "error: Why.Full(\"disk\")\n"),
        ("def main() -> result<unit, i64> {\n    println(\"start\")\n    err(7)\n}\n".to_owned(), "error: 7\n"),
    ];
    for (source, error) in cases {
        let program = Program::new(&source);
        for (args, interpreted) in [
            (&["run", "--no-cache", "main.iris"][..], false),
            (&["--emit", "eval", "main.iris"][..], false),
            (&["--emit", "eval", "main.iris"][..], true),
        ] {
            let found = said(&program.iris(args, interpreted));
            let wanted = (1, "start\n".to_owned(), error.to_owned());
            assert_eq!(
                found, wanted,
                "{args:?}, interpreted: {interpreted}\n{source}"
            );
        }
        let app = program.0.join("app.exe");
        let built = program.iris(&["build", "main.iris", "-o", "app.exe"], false);
        assert!(built.status.success(), "{}", text(&built.stderr));
        let ran = Command::new(app).output().expect("run the program");
        assert_eq!(said(&ran), (1, "start\n".to_owned(), error.to_owned()));
    }
}

#[test]
fn a_main_that_gives_an_ok_has_not() {
    let program = Program::new(&format!(
        "{SAVE}def main() -> result<unit, str> {{\n    save(true)?\n    println(\"saved\")\n    ok(())\n}}\n"
    ));
    let ran = said(&program.iris(&["run", "--no-cache", "main.iris"], false));
    assert_eq!(ran, (0, "saved\n".to_owned(), String::new()));
    for interpreted in [false, true] {
        let ran = said(&program.iris(&["--emit", "eval", "main.iris"], interpreted));
        assert_eq!(ran, (0, "saved\nok(unit)\n".to_owned(), String::new()));
    }
}

/// Only a whole number is an exit status. Anything else ended the program with a part of its address.
#[test]
fn a_main_that_gives_no_number_ends_with_0() {
    let cases = [
        ("str", "\"a\"", 0),
        ("f64", "1.5", 0),
        ("bool", "true", 0),
        ("list<i64>", "[1, 2]", 0),
        ("option<i64>", "none()", 0),
        ("(i64, str)", "(1, \"b\")", 0),
        ("i64", "3", 3),
        ("i32", "3", 3),
        ("u8", "3", 3),
    ];
    for (ty, value, status) in cases {
        let source = format!(
            "def main() -> {ty} {{\n    println(\"ran\")\n    val x: {ty} = {value}\n    x\n}}\n"
        );
        let program = Program::new(&source);
        let ran = said(&program.iris(&["run", "--no-cache", "main.iris"], false));
        assert_eq!(ran, (status, "ran\n".to_owned(), String::new()), "{ty}");
        let evaluated = said(&program.iris(&["--emit", "eval", "main.iris"], true)).0;
        assert_eq!(evaluated, status, "{ty}, interpreted");
    }
}

/// The lines of `source` that W0007 is about.
fn warned_lines(source: &str) -> Vec<usize> {
    let program = Program::new(source);
    let (status, _, errors) = said(&program.iris(&["run", "--no-cache", "main.iris"], false));
    assert_eq!(status, 0, "{source}\n{errors}");
    let mut lines = Vec::new();
    let mut ours = false;
    for line in errors.lines() {
        if line.starts_with("warning") {
            ours = line.starts_with("warning[W0007]");
        } else if let Some(at) = line.trim_start().strip_prefix("--> main.iris:") {
            if std::mem::take(&mut ours) {
                lines.push(at.split(':').next().unwrap().parse().unwrap());
            }
        }
    }
    lines
}

#[test]
fn a_result_that_nobody_looks_at_is_pointed_out() {
    let source = format!(
        "{SAVE}record Store {{ n: i64 }}
impl Store {{ def put(self) -> result<i64, str> {{ err(\"no\") }} }}
def main() -> i64 {{
    save(false)
    val s = Store {{ n: 1 }}
    s.put()
    for i in 0..1 {{ save(true) }}
    if true {{ save(false) }}
    when 3 {{ 3 => save(true), _ => save(false) }}
    val f = |n: i64| {{
        save(true)
        n
    }}
    println(f(1))
    0
}}
"
    );
    assert_eq!(warned_lines(&source), [7, 9, 10, 11, 12, 12, 14]);
}

/// A working directory behind a link, or with a short name as `RUNNER~1`, is the same folder.
#[test]
fn a_warning_names_the_file_as_seen_from_here() {
    let source = format!("{SAVE}def main() -> i64 {{\n    save(true)\n    0\n}}\n");
    let program = Program::new(&source);
    let link = program.0.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&program.0, &link).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([&link, &program.0])
        .output()
        .unwrap()
        .status
        .success());
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["run", "--no-cache", "main.iris"])
        .current_dir(&link)
        .output()
        .unwrap();
    let errors = text(&out.stderr);
    assert!(errors.contains("--> main.iris:5:5"), "{errors}");
}

#[test]
fn a_result_that_is_used_is_not() {
    let source = format!(
        "{SAVE}def all() -> result<unit, str> {{
    save(true)?
    save(true)
}}
def main() -> i64 {{
    val _ = save(false)
    val kept = save(true)
    unwrap(save(true))
    when all() {{ ok(()) => println(\"fine\"), err(e) => println(e) }}
    if is_ok(kept) {{ println(\"kept\") }}
    val xs: list<result<unit, str>> = list()
    push(xs, save(true))
    0
}}
"
    );
    assert_eq!(warned_lines(&source), Vec::<usize>::new());
}

#[test]
fn a_test_can_give_a_result() {
    let program = Program::new(&format!(
        "{SAVE}def test_fine() -> result<unit, str> {{ save(true) }}
def test_broken() -> result<unit, str> {{ save(false) }}
@test
def forgotten() {{ assert(true) }}
"
    ));
    let (status, _, report) = said(&program.iris(&["test", "main.iris", "--no-color"], false));
    assert_eq!(status, 1, "{report}");
    let line = |name: &str| {
        let found = report
            .lines()
            .find(|l| l.contains(&format!("test {name} ")));
        found.unwrap_or_else(|| panic!("no {name} in\n{report}"))
    };
    assert!(line("test_fine").contains("PASS"), "{report}");
    assert!(
        line("test_broken").contains("FAIL") && report.contains("error: disk full"),
        "{report}"
    );
    assert!(
        line("forgotten").contains("begins with `test_`"),
        "{report}"
    );
}
