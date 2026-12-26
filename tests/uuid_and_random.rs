//! `uuid()` and `random_bytes_hex` come from the operating system's random
//! source. The native `uuid()` began from the clock in whole seconds, so
//! programs started in the same second got the same IDs (known-issues #288).

use std::collections::HashSet;
use std::process::Command;

const PROGRAM: &str = r#"bring std.crypto

def main() -> i64 {
    for _ in 0..1000 {
        println(uuid())
    }
    val bytes = random_bytes_hex(16)
    assert(len(bytes) == 32)
    assert(random_bytes_hex(16) != bytes)
    assert(random_bytes_hex(0) == "")
    assert(len(random_bytes_hex(1100000)) == 2200000)
    0
}
"#;

fn check(ids: &str, seen: &mut HashSet<String>) {
    let mut count = 0;
    for id in ids.lines().filter(|line| line.len() == 36) {
        let bytes = id.as_bytes();
        for (at, byte) in bytes.iter().enumerate() {
            match at {
                8 | 13 | 18 | 23 => assert_eq!(*byte, b'-', "{id}"),
                14 => assert_eq!(*byte, b'4', "the version of {id}"),
                19 => assert!(b"89ab".contains(byte), "the variant of {id}"),
                _ => assert!(
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
                    "{id}"
                ),
            }
        }
        assert!(seen.insert(id.to_owned()), "{id} came twice");
        count += 1;
    }
    assert_eq!(count, 1000, "{ids}");
}

#[test]
fn programs_started_together_get_different_ids() {
    let dir = std::env::temp_dir().join(format!("iris_uuid_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the test folder");
    let source = dir.join("ids.iris");
    std::fs::write(&source, PROGRAM).expect("write the program");
    let program = dir.join(if cfg!(windows) { "ids.exe" } else { "ids" });
    let built = Command::new(env!("CARGO_BIN_EXE_iris"))
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&program)
        .output()
        .expect("build the program");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );

    let started: Vec<_> = (0..4)
        .map(|_| {
            Command::new(&program)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("start the program")
        })
        .collect();
    let mut seen = HashSet::new();
    for child in started {
        let output = child.wait_with_output().expect("wait for the program");
        assert!(output.status.success());
        check(&String::from_utf8_lossy(&output.stdout), &mut seen);
    }

    let interpreted = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["--emit", "eval"])
        .arg(&source)
        .env("IRIS_FORCE_INTERP", "1")
        .output()
        .expect("run the interpreter");
    assert!(
        interpreted.status.success(),
        "{}",
        String::from_utf8_lossy(&interpreted.stderr)
    );
    check(&String::from_utf8_lossy(&interpreted.stdout), &mut seen);
    let _ = std::fs::remove_dir_all(&dir);
}
