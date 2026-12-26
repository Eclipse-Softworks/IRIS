//! The options before or after a command hold for every command.
//!
//! `--sandbox` and `--strict-effects` were read only by the commands that
//! compile one program: `iris test --sandbox` ran the tests with no sandbox,
//! and `iris check --strict-effects` said "no errors" about a function whose
//! `effect` clause left an effect out (known-issues #289 and #290).

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn iris(args: &[&str], dir: &std::path::Path) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("start iris");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

/// A folder of its own for one test, removed afterwards.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!("iris_global_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the test folder");
        for (file, text) in files {
            std::fs::write(dir.join(file), text).expect("write a test program");
        }
        Folder(dir)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const SHELL: &str = r#"@test
def test_shell() -> i64 {
    assert(len(exec_cmd("echo reached")) > 0)
    0
}

def main() -> i64 {
    assert(len(exec_cmd("echo reached")) > 0)
    0
}
"#;

#[test]
fn every_command_that_runs_a_program_keeps_the_sandbox() {
    let folder = Folder::new("sandbox", &[("shell.iris", SHELL)]);
    let commands: [&[&str]; 4] = [
        &["run", "shell.iris"],
        &["test", "shell.iris"],
        &["bench", "--iterations", "1", "shell.iris"],
        &["profile", "shell.iris"],
    ];
    std::thread::scope(|scope| {
        for command in commands {
            let dir = &folder.0;
            scope.spawn(move || {
                let mut sandboxed = command.to_vec();
                sandboxed.push("--sandbox");
                let (ok, text) = iris(&sandboxed, dir);
                assert!(!ok, "{sandboxed:?} ran a shell command:\n{text}");
                assert!(
                    text.contains("process execution denied"),
                    "{sandboxed:?}:\n{text}"
                );
            });
        }
    });
    // Without the option the program may do it.
    let (ok, text) = iris(&["test", "shell.iris"], &folder.0);
    assert!(ok, "{text}");
}

#[test]
fn bug_report_passes_the_options_on() {
    let folder = Folder::new("report", &[("shell.iris", SHELL)]);
    let (ok, text) = iris(
        &[
            "bug-report",
            "--run",
            "--sandbox",
            "-o",
            "out",
            "shell.iris",
        ],
        &folder.0,
    );
    assert!(ok, "{text}");
    for name in ["native-run.txt", "interpreter-run.txt"] {
        let run = std::fs::read_to_string(folder.0.join("out").join(name)).expect("read a run");
        assert!(run.contains("process execution denied"), "{name}:\n{run}");
    }
}

const EFFECTS: &str = r#"record Bell { n: i64 }

impl Bell {
    def ring(self: &Bell) -> i64 effect pure {
        println("ring");
        self.n
    }
}

def shout(s: &str) -> i64 effect alloc {
    println(s);
    1
}

def quiet() -> i64 {
    println("quiet");
    1
}

def main() -> i64 { 0 }
"#;

#[test]
fn check_reports_strict_effects_where_they_are() {
    let folder = Folder::new(
        "effects",
        &[
            ("lib.iris", EFFECTS),
            (
                "main.iris",
                "bring \"lib.iris\"\n\ndef main() -> i64 { 0 }\n",
            ),
        ],
    );
    let (ok, text) = iris(&["check", "lib.iris"], &folder.0);
    assert!(ok, "without the option it is no error:\n{text}");
    for args in [
        &["check", "--strict-effects", "lib.iris"][..],
        &["--strict-effects", "check", "lib.iris"],
        &["test", "--strict-effects", "lib.iris"],
        &["build", "--strict-effects", "lib.iris"],
        &["check", "--strict-effects", "main.iris"],
    ] {
        let (ok, text) = iris(args, &folder.0);
        assert!(!ok, "{args:?} passed:\n{text}");
        if args[0] == "test" {
            assert!(text.contains("E0309"), "{args:?}:\n{text}");
            continue;
        }
        for (code, place, clause) in [
            ("E0309", "lib.iris:4:9", "effect io"),
            ("E0309", "lib.iris:10:5", "effect alloc, io"),
            ("E0307", "lib.iris:15:5", "effect io"),
        ] {
            assert!(text.contains(code), "{args:?} lacks {code}:\n{text}");
            assert!(text.contains(place), "{args:?} lacks {place}:\n{text}");
            assert!(text.contains(clause), "{args:?} lacks {clause}:\n{text}");
        }
    }
}

/// `iris bench` reads what the program brings, and `iris test` and `iris
/// bench` show where a type error is (known-issues #292).
#[test]
fn bench_reads_brought_files_and_errors_have_a_place() {
    let folder = Folder::new(
        "bench",
        &[
            (
                "good.iris",
                "bring std.math\n\ndef main() -> i64 { clamp_i64(5, 0, 0) }\n",
            ),
            (
                "bad.iris",
                "@test\ndef test_a() -> i64 {\n    val x: i64 = \"no\"\n    0\n}\n",
            ),
        ],
    );
    let (ok, text) = iris(&["bench", "--iterations", "2", "good.iris"], &folder.0);
    assert!(ok, "{text}");
    for phase in ["Parse", "Compile", "Build", "Run", "Total"] {
        assert!(text.contains(phase), "no {phase} in:\n{text}");
    }
    for command in ["bench", "test"] {
        let (ok, text) = iris(&[command, "bad.iris"], &folder.0);
        assert!(!ok, "{command}:\n{text}");
        assert!(text.contains("E0202"), "{command}:\n{text}");
        assert!(text.contains("bad.iris:3:18"), "{command}:\n{text}");
    }
}

/// `iris explain` on the code of an effect error is about effects.
#[test]
fn effect_codes_are_explained() {
    for code in ["E0304", "E0305", "E0306", "E0307", "E0308", "E0309"] {
        let text = iris::explain::explain(code).unwrap_or_else(|| panic!("{code}"));
        assert!(text.to_lowercase().contains("effect"), "{code}: {text}");
    }
}
