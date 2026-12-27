//! Every public stdlib function tracked here needs a call in an asserting source.
//! This lexical check finds missing calls. The corpus and integration tests
//! execute the fixtures and check their results. Optional backends need
//! their own environment to run.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `module.function` for every `pub def` in `src/stdlib/*.iris`.
fn public_functions() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let dir = root().join("src/stdlib");
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("iris") {
            continue;
        }
        let module = path.file_stem().unwrap().to_string_lossy().into_owned();
        let source = std::fs::read_to_string(&path).unwrap();
        for line in source.lines() {
            if let Some(rest) = line.strip_prefix("pub def ") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    out.insert(format!("{module}.{name}"));
                }
            }
        }
    }
    out
}

/// An asserting source file: its text, and whether it is Rust (whose own
/// method calls, `.len()`, must not count as calls to the stdlib).
struct Source {
    text: String,
    rust: bool,
}

fn collect(dir: &Path, out: &mut Vec<Source>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if path.is_dir() {
            collect(&path, out);
        } else if (ext == "iris" || ext == "rs") && !path.ends_with("stdlib_coverage.rs") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if text.contains("assert") {
                    out.push(Source {
                        text,
                        rust: ext == "rs",
                    });
                }
            }
        }
    }
}

/// Whether `name(` occurs as a call, not as the tail of a longer name. In
/// IRIS `x.name()` is a call too (extension methods); in Rust it is not ours.
fn calls(source: &Source, name: &str) -> bool {
    let text = source.text.as_str();
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(at) = text[from..].find(name) {
        let start = from + at;
        let end = start + name.len();
        let before_ok = start == 0
            || !(bytes[start - 1].is_ascii_alphanumeric()
                || bytes[start - 1] == b'_'
                || (source.rust && bytes[start - 1] == b'.'));
        let rest = text[end..].trim_start_matches([' ', '\t']);
        if before_ok && rest.starts_with('(') {
            return true;
        }
        from = end;
    }
    false
}

fn untested_now() -> BTreeSet<String> {
    let mut texts = Vec::new();
    collect(&root().join("tests"), &mut texts);
    collect(&root().join("projects"), &mut texts);
    public_functions()
        .into_iter()
        .filter(|qualified| {
            let name = qualified.split_once('.').unwrap().1;
            !texts.iter().any(|t| calls(t, name))
        })
        .collect()
}

#[test]
fn isolated_file_and_model_calls() {
    use std::process::Command;
    for name in [
        "stdlib_files",
        "stdlib_models",
        "stdlib_native",
        // With whatever ONNX Runtime the computer has, such as the one that
        // comes with Windows. ml_libraries.rs requires all three libraries.
        "stdlib_onnx",
    ] {
        let source = root().join("tests/fixtures").join(format!("{name}.iris"));
        for backend in ["0", "1"] {
            if backend == "1" && name == "stdlib_native" {
                continue;
            }
            let work =
                std::env::temp_dir().join(format!("iris-{name}-{}-{backend}", std::process::id()));
            std::fs::create_dir(&work).unwrap();
            if name == "stdlib_onnx" {
                for graph in ["identity.onnx", "add_const.onnx", "matmul.onnx"] {
                    let mut bytes = std::fs::read(source.with_file_name(graph)).unwrap();
                    // The exporter tagged these opset-12 graphs with IR 13.
                    // They only use IR 8 features. Lower the version field on
                    // the temporary copies for the Windows inbox ORT 1.17.
                    assert_eq!(&bytes[..2], &[8, 13]);
                    bytes[1] = 8;
                    std::fs::write(work.join(graph), bytes).unwrap();
                }
            }
            let result = Command::new(env!("CARGO_BIN_EXE_iris"))
                .current_dir(&work)
                .env("IRIS_NATIVE_TIMEOUT", "120")
                .env("IRIS_FORCE_INTERP", backend)
                .env_remove("IRIS_TEST_MISSING_LLM_KEY")
                .args(["--emit", "eval"])
                .arg(&source)
                .output();
            std::fs::remove_dir_all(&work).unwrap();
            let out = result.unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if name == "stdlib_onnx" && stderr.contains("iris: ONNX Runtime not found") {
                // Then the interpreter has none either, and may say so differently.
                eprintln!("skipping ONNX graph tests: {stderr}");
                break;
            }
            assert!(
                out.status.success(),
                "{name} interpreter={backend}: {stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            if name == "stdlib_onnx" {
                assert!(stdout.contains("ONNX identity, addition and matrix product passed"));
            } else if name == "stdlib_files" {
                for marker in [
                    "probe",
                    "test warning",
                    "phase=ready",
                    "Samples",
                    "FAIL [assert_none] expected-none",
                    "FAIL [assert_err] expected-error",
                    "FAIL [assert_approx_eq] outside-tolerance",
                ] {
                    assert!(stdout.contains(marker), "{name} missing {marker}: {stdout}");
                }
            }
        }
    }
}

/// http_serve_mt runs forever. Own the process so even a failed assertion
/// closes the listener and joins the child.
#[test]
fn threaded_server_responds_to_two_connections() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    struct Server(Child, PathBuf);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
            let _ = std::fs::remove_file(&self.1);
        }
    }

    let exe = std::env::temp_dir().join(format!(
        "iris-http-contract-{}{}",
        std::process::id(),
        std::env::consts::EXE_SUFFIX
    ));
    let build = Command::new(env!("CARGO_BIN_EXE_iris"))
        .args(["--emit", "binary", "-o"])
        .arg(&exe)
        .arg(root().join("tests/fixtures/stdlib_http_server.iris"))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = Server(
        Command::new(&exe)
            .env("IRIS_CONTRACT_PORT", address.port().to_string())
            .spawn()
            .unwrap(),
        exe,
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    for (path, status, body) in [("/one", "200 OK", "one"), ("/other", "404 Not Found", "")] {
        let mut stream = loop {
            assert!(
                server.0.try_wait().unwrap().is_none(),
                "unexpected server exit"
            );
            if let Ok(s) = TcpStream::connect_timeout(&address, Duration::from_millis(250)) {
                break s;
            }
            assert!(Instant::now() < deadline, "server never listened");
            std::thread::sleep(Duration::from_millis(25));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        let expected = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut response = vec![0; expected.len()];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(response, expected.as_bytes());
    }
}

#[test]
fn every_public_stdlib_function_has_an_asserting_caller() {
    let missing = untested_now();
    assert!(
        missing.is_empty(),
        "add a test that checks the result of each uncovered function:\n{missing:#?}"
    );
}
