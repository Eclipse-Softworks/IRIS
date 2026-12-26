//! Programs that read keys and passwords, with their input and output in pipes:
//! both backends read the same, stop at the end of the input and print the same
//! (known-issues #296). What a terminal does is not tested here.

use std::io::Write;
use std::process::{Command, Stdio};

const PROGRAM: &str = r#"def main() -> i64 {
    println(read_key())
    println("[" + read_line() + "]")
    println("[" + read_password("password: ") + "]")
    println(read_i64())
    println("[" + read_password() + "]")
    println("[" + read_line() + "]")
    println(read_key())
    println(read_key())
    println("[" + read_password() + "]")
    println("[" + read_line() + "]")
    println(term_rows())
    println(term_cols())
    term_clear()
    term_cursor(2, 5)
    term_show_cursor(0)
    term_show_cursor(1)
    term_set_color(1, 2)
    term_reset()
    println("end")
    0
}
"#;

const INPUT: &str = "kabc\r\ns\u{e9}cret \u{6f22}\n42\n\nlast\r";

const EXPECTED: &str = "107
[abc]
password: [s\u{e9}cret \u{6f22}]
42
[]
[last]
-1
-1
[]
[]
24
80
\u{1b}[2J\u{1b}[H\u{1b}[2;5H\u{1b}[?25l\u{1b}[?25h\u{1b}[38;5;1m\u{1b}[48;5;2m\u{1b}[0mend
";

#[test]
fn piped_input_reads_the_same_on_both_backends() {
    let source = std::env::temp_dir().join(format!("iris_keyboard_{}.iris", std::process::id()));
    std::fs::write(&source, PROGRAM).expect("write the program");
    for interpreted in [false, true] {
        let mut iris = Command::new(env!("CARGO_BIN_EXE_iris"));
        iris.arg("run").arg(&source).env_remove("IRIS_FORCE_INTERP");
        if interpreted {
            iris.env("IRIS_FORCE_INTERP", "1");
        }
        let mut running = iris
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run the program");
        let mut input = running.stdin.take().expect("its input");
        input.write_all(INPUT.as_bytes()).expect("write to it");
        drop(input);
        let ran = running.wait_with_output().expect("wait for the program");
        let printed = String::from_utf8_lossy(&ran.stdout).replace("\r\n", "\n");
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            printed.starts_with(EXPECTED),
            "interpreted: {interpreted}\n{printed:?}\n{EXPECTED:?}"
        );
    }
    let _ = std::fs::remove_file(&source);
}
