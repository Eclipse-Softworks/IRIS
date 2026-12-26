//! `iris` says so when a closure, a `spawn` block or a `par for` writes to its
//! copy of an outer variable (W0005), at the line, and builds the program.

use std::path::PathBuf;
use std::process::Command;

/// Checks the program in `files`, whose first is the main one, in a folder of
/// its own, and gives what `iris check` printed. It has to succeed.
fn check(name: &str, files: &[(&str, &str)]) -> String {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("iris_copied_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a folder for the test");
    for (file, text) in files {
        std::fs::write(dir.join(file), text).expect("a source file");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("check")
        .arg(files[0].0)
        .current_dir(&dir)
        .output()
        .expect("iris runs");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success(), "{said}");
    said
}

#[test]
fn a_lost_write_is_shown_with_its_line() {
    let said = check(
        "closure",
        &[(
            "main.iris",
            "def each(xs: list<f64>, f: |f64| -> f64) {\n    for x in xs { f(x) }\n}\n\
             def main() -> i64 {\n    var sum = 0.0\n    val xs: list<f64> = [1.5, 2.0]\n    \
             each(xs, |x: f64| { sum = sum + x; x })\n    assert(sum == 0.0)\n    return 0\n}\n",
        )],
    );
    assert!(
        said.contains("warning[W0005]: this changes a copy of `sum`"),
        "{said}"
    );
    assert!(said.contains("main.iris:7:25"), "{said}");
    assert!(
        said.contains("each(xs, |x: f64| { sum = sum + x; x })"),
        "{said}"
    );
    assert!(said.contains("use a loop"), "{said}");
}

#[test]
fn a_brought_file_is_named_and_the_library_is_not() {
    let said = check(
        "brought",
        &[
            (
                "main.iris",
                "bring std.ui\nbring std.rl\nbring \"part.iris\"\n\
                 def main() -> i64 {\n    assert(count(3) == 0)\n    return 0\n}\n",
            ),
            (
                "part.iris",
                "// one more line\npub def count(n: i64) -> i64 {\n    var done = 0\n    \
                 par for i in 0..n { done = done + 1 }\n    return done\n}\n",
            ),
        ],
    );
    assert!(said.contains("part.iris:4:25"), "{said}");
    assert!(said.contains("use an `atomic`"), "{said}");
    assert_eq!(said.matches("W0005").count(), 1, "{said}");
    assert!(!said.contains("<stdlib>"), "{said}");
}

#[test]
fn a_program_without_lost_writes_gets_no_warning() {
    let said = check(
        "none",
        &[(
            "main.iris",
            "record C { n: i64 }\ndef add(c: &mut C, xs: list<i64>) -> unit {\n    \
             val put = |x: i64| { c.n = c.n + x; x }\n    for x in xs { put(x) }\n}\n\
             def main() -> i64 {\n    var c = C { n: 1 }\n    val xs: list<i64> = list()\n    \
             push(xs, 4)\n    add(&mut c, xs)\n    assert(c.n == 5)\n    return 0\n}\n",
        )],
    );
    assert!(!said.contains("W0005"), "{said}");
}
