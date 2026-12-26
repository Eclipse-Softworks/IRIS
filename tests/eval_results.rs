//! What `--emit eval` prints for the entry function's result, on both backends.
//!
//! The native wrapper gave every result that is not a number to the function
//! that prints text, so a list or a record came out as raw memory
//! (known-issues #301).

use std::process::Command;

/// What `source` prints when evaluated, natively or interpreted.
fn eval(source: &str, status: i32, interpreted: bool) -> String {
    let file = std::env::temp_dir().join(format!("iris_eval_{:016x}.iris", rand::random::<u64>()));
    std::fs::write(&file, source).unwrap();
    let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"));
    iris.args(["--emit", "eval"]).arg(&file);
    if interpreted {
        iris.env("IRIS_FORCE_INTERP", "1");
    } else {
        iris.env_remove("IRIS_FORCE_INTERP")
            .env("IRIS_LEAK_CHECK", "1");
    }
    let out = iris.output().expect("run iris");
    let _ = std::fs::remove_file(&file);
    // The leak check reports on stderr.
    assert!(
        out.status.code() == Some(status) && out.stderr.is_empty(),
        "{source}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}

#[test]
fn every_result_is_printed_as_text() {
    let cases = [
        ("def main() -> option<i64> { some(3) }", "some(3)\n"),
        (
            "def main() -> list<str> {\n    println(\"first\")\n    [\"a\", \"b\"]\n}",
            "first\n[\"a\", \"b\"]\n",
        ),
        ("def main() -> (i64, str) { (1, \"z\") }", "(1, \"z\")\n"),
        ("def main() -> result<i64, str> { ok(4) }", "ok(4)\n"),
        ("def main() -> [i64; 3] { [1, 2, 3] }", "[1, 2, 3]\n"),
        (
            "record P { x: i64, name: str }\ndef main() -> P { P { x: 1, name: \"n\" } }",
            "P { x: 1, name: \"n\" }\n",
        ),
        (
            "choice C { A, B(i64) }\ndef main() -> C { C.B(5) }",
            "C.B(5)\n",
        ),
        (
            "def main() -> map<str, i64> {\n    val m: map<str, i64> = map()\n    map_set(m, \"k\", 2)\n    m\n}",
            "{\"k\": 2}\n",
        ),
        ("def main() -> str { \"a\" + to_str(1) }", "a1\n"),
        ("def main() -> f64 { 1.5 }", "1.5\n"),
        ("def main() { println(\"only this\") }", "only this\n"),
        // The first function without parameters stands in for `main`.
        ("pub def first() -> list<i64> { [1, 2] }", "[1, 2]\n"),
        // These have no text.
        ("def main() -> |i64| -> i64 { |x: i64| x + 1 }", ""),
        ("def main() -> chan<i64> { channel() }", ""),
    ];
    for (source, says) in cases {
        assert_eq!(eval(source, 0, false), says, "native: {source}");
        assert_eq!(eval(source, 0, true), says, "interpreted: {source}");
    }
}

/// A whole number is also the exit status.
#[test]
fn a_number_is_printed_and_becomes_the_status() {
    for ty in ["i64", "i32", "u8"] {
        let source = format!("def main() -> {ty} {{\n    val x: {ty} = 100\n    x\n}}");
        assert_eq!(eval(&source, 100, false), "100\n", "native: {ty}");
        assert_eq!(eval(&source, 100, true), "100\n", "interpreted: {ty}");
    }
}
