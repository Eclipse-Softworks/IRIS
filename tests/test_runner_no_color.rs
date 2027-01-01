//! Integration test ensuring `iris test` omits ANSI escape codes when output is captured.

use std::process::Command;

#[test]
fn iris_test_omits_ansi_escapes_when_captured() {
    let dir = std::env::temp_dir().join(format!("iris_test_no_color_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let test_file = dir.join("sample_test.iris");
    std::fs::write(&test_file, "def test_pass() -> i64 { return 0 }\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("test")
        .arg(&test_file)
        .env_remove("NO_COLOR")
        .output()
        .expect("run iris test");

    let _ = std::fs::remove_dir_all(&dir);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "iris test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("PASS") && stderr.contains("test result: ok."),
        "unexpected test runner output:\n{stderr}"
    );
    assert!(
        !stdout.contains('\x1b') && !stderr.contains('\x1b'),
        "captured `iris test` output should not contain ANSI escapes:\nstdout: {stdout:?}\nstderr: {stderr:?}"
    );
}
