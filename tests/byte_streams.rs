//! `std.buffer` reads standard input and writes standard output byte by byte: zeros,
//! line ends of both kinds and bytes that are no text come through unchanged, on both
//! backends.

use std::io::Write;
use std::process::{Command, Stdio};

const PROGRAM: &str = r#"bring std.buffer
def main() -> i64 {
    val all = input_bytes()
    assert(output_bytes(&list_reverse(all)))
    assert(output_bytes(&all))
    return 0
}
"#;

fn run(native: bool, input: &[u8]) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!("iris_bytes_{}_{native}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bytes.iris");
    std::fs::write(&file, PROGRAM).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
    if native {
        command
            .arg("run")
            .env("IRIS_NO_INTERP_FALLBACK", "1")
            .env_remove("IRIS_FORCE_INTERP");
    } else {
        command
            .args(["--emit", "eval"])
            .env("IRIS_FORCE_INTERP", "1");
    }
    let mut child = command
        .arg(&file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "native {native}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
fn eprintln_writes_to_standard_error() {
    let dir = std::env::temp_dir().join(format!("iris_eprintln_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("eprintln.iris");
    std::fs::write(
        &file,
        "def main() -> i64 {\n    println(\"to one\")\n    eprintln(\"to the other\")\n    \
         eprintln([1, 2])\n    return 0\n}\n",
    )
    .unwrap();
    for native in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
        if native {
            command.arg("run").env_remove("IRIS_FORCE_INTERP");
        } else {
            command
                .args(["--emit", "eval"])
                .env("IRIS_FORCE_INTERP", "1");
        }
        let output = command.arg(&file).output().unwrap();
        let out = String::from_utf8_lossy(&output.stdout).replace('\r', "");
        let err = String::from_utf8_lossy(&output.stderr).replace('\r', "");
        assert!(
            out.starts_with("to one\n") && !out.contains("other"),
            "native {native}: {out}"
        );
        assert!(
            err.contains("to the other\n[1, 2]\n"),
            "native {native}: {err}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bytes_come_through_unchanged() {
    // More than one buffer full, with every byte there is.
    let mut input = b"one\r\ntwo\n\0three\x1a\xff\xfe\r".to_vec();
    input.extend((0..200_000u32).map(|i| (i * 7 % 256) as u8));
    let mut expected: Vec<u8> = input.iter().rev().copied().collect();
    expected.extend(&input);
    assert!(run(true, &input) == expected, "native bytes changed");
    let interpreted = run(false, &input);
    // `--emit eval` prints the value of `main` after what the program wrote.
    assert!(
        interpreted.starts_with(&expected),
        "interpreted bytes changed"
    );
}

/// A large file on standard input is mapped on Windows, and read by several threads
/// elsewhere. The list is the program's own all the same: the file does not change with it.
#[test]
fn a_large_file_is_read_whole() {
    let dir = std::env::temp_dir().join(format!("iris_large_input_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let program = dir.join("large.iris");
    std::fs::write(
        &program,
        r#"bring std.buffer
def mixed(all: &list<u8>) -> i64 {
    var sum = 0
    for i in 0..len(all) { sum = (sum * 31 + (all[i] to i64)) % 1000003 }
    return sum
}
def main() -> i64 {
    if len(args()) > 1 { println(read_line()) }
    val all = input_bytes()
    println(f"{len(all)} {mixed(&all)}")
    println(f"{len(input_bytes())}")
    for i in 0..len(all) { all[i] = 7 }
    push(all, 9)
    push(all, 8)
    println(f"{len(all)} {all[len(all) - 3]} {all[len(all) - 1]} {mixed(&all)}")
    return 0
}
"#,
    )
    .unwrap();
    // Not a multiple of anything the runtime reads at a time.
    let mut input = b"first line\n".to_vec();
    input.extend((0..20_000_003u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8));
    let file = dir.join("input.bin");
    std::fs::write(&file, &input).unwrap();
    let mixed = |bytes: &mut dyn Iterator<Item = u8>| {
        bytes.fold(0u64, |sum, b| (sum * 31 + u64::from(b)) % 1_000_003)
    };
    let exe = dir.join("large.exe");
    let built = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["build", "-o"])
        .args([&exe, &program])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    for skipped in [0, b"first line\n".len()] {
        let rest = &input[skipped..];
        let mut command = Command::new(&exe);
        if skipped > 0 {
            command.arg("line");
        }
        let output = command
            .stdin(std::fs::File::open(&file).unwrap())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&output.stdout).replace('\r', "");
        let first = if skipped > 0 { "first line\n" } else { "" };
        let n = rest.len();
        let sevens = std::iter::repeat_n(7, n);
        assert_eq!(
            out,
            format!(
                "{first}{n} {}\n0\n{} 7 8 {}\n",
                mixed(&mut rest.iter().copied()),
                n + 2,
                mixed(&mut sevens.chain([9, 8])),
            ),
            "skipped {skipped}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert!(
        std::fs::read(&file).unwrap() == input,
        "the file has changed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
