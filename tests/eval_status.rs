//! Only integer entry results determine the status of --emit eval.
use std::process::Command;

#[test]
fn eval_distinguishes_numbers_in_stdout_from_integer_results() {
    let file = std::env::temp_dir().join(format!("iris_eval_status_{}.iris", std::process::id()));
    for (ty, body, text, status) in [
        ("unit", "println(42)", "42\n", 0),
        ("str", r#""42""#, "42\n", 0),
        ("i64", "println(42); 0", "42\n0\n", 0),
        ("i64", "42", "42\n", 42),
        ("i64", "256", "256\n", 1),
        ("i64", "-1", "-1\n", 255),
    ] {
        let src = format!("def main() -> {ty} {{ {body} }}");
        std::fs::write(&file, &src).unwrap();
        for interpreter in [false, true] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_iris"));
            cmd.args(["--no-cache", "--emit", "eval"])
                .arg(&file)
                .env_remove("IRIS_FORCE_INTERP")
                .env_remove("IRIS_INTERP_FALLBACK");
            if interpreter {
                cmd.env("IRIS_FORCE_INTERP", "1");
            }
            let out = cmd.output().expect("run iris");
            let stderr = String::from_utf8_lossy(&out.stderr);
            let context = format!("{src}, interpreter={interpreter}: {stderr}");
            assert_eq!(out.status.code(), Some(status), "{context}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), text, "{context}");
        }
    }
    std::fs::remove_file(file).unwrap();
}
