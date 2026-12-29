//! Phase 3.4: First-class `std.evolve` stdlib module verification.
//!
//! Verifies:
//! 1. Host IRIS program using `bring std.evolve` can open a governed coordinator,
//!    call generation 1, reject a bad candidate, promote generation 2, verify the
//!    SHA-256 audit chain, and roll back carrying live state.
//! 2. Standalone native binaries fail closed on `std.evolve` when no compiler host
//!    is attached.
//! 3. Evolution candidates importing `std.evolve` are rejected by Gate 2 (`language_safety`).

use std::path::{Path, PathBuf};
use std::process::Command;

use iris::codegen::llvm_orc::is_orc_jit_available;
use iris::evolution::manifest::{
    HostAbi, ProgramEntrypoint, ProgramManifest, PROGRAM_MANIFEST_SCHEMA,
};
use iris::evolution::{
    compile_candidate, CanaryCase, EvolutionCoordinator, EvolutionError, EvolutionGate,
    EvolutionPolicy,
};

fn iris_bin() -> &'static str {
    env!("CARGO_BIN_EXE_iris")
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "iris_std_evolve_{name}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn std_evolve_host_workflow_and_fail_closed_native() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; std_evolve test skipped");
        return;
    }

    let dir = TestDir::new("host");
    let audit_path = dir.0.join("audit.jsonl");
    let audit_esc = audit_path.to_string_lossy().replace('\\', "\\\\");

    let host_src = format!(
        r#"bring std.evolve

def main() -> i64 effect io, alloc, throw {{
    val manifest = "{{\"schema\":\"iris-evolution-program/2\",\"program_id\":\"edge_std\",\"entrypoints\":[{{\"gateway\":\"score\",\"symbol\":\"score\",\"abi\":\"json_v1\"}}]}}";
    val v1 = "var n: i64 = 0\ndef score(req: str) -> str effect alloc {{\n    n = n + 1;\n    \"{{\\\"ok\\\":false,\\\"v\\\":1,\\\"n\\\":\" + to_str(n) + \"}}\"\n}}\ndef test_program() -> i64 effect alloc, throw {{\n    assert(len(score(\"ping\")) > 0);\n    0\n}}\ndef test_transaction_rollback() -> i64 effect alloc, transaction, throw {{\n    val p: list<i64> = list(1);\n    transaction_begin();\n    list_push(p, 2);\n    transaction_rollback();\n    assert(list_len(p) == 1);\n    0\n}}\n";
    val v2 = "var n: i64 = 0\ndef score(req: str) -> str effect alloc {{\n    n = n + 1;\n    \"{{\\\"ok\\\":true,\\\"v\\\":2,\\\"n\\\":\" + to_str(n) + \"}}\"\n}}\ndef test_program() -> i64 effect alloc, throw {{\n    assert(len(score(\"ping\")) > 0);\n    0\n}}\ndef test_transaction_rollback() -> i64 effect alloc, transaction, throw {{\n    val p: list<i64> = list(1);\n    transaction_begin();\n    list_push(p, 2);\n    transaction_rollback();\n    assert(list_len(p) == 1);\n    0\n}}\n";
    val bad = "def score(req: str) -> str {{ req }}\n";
    val scenarios = "[{{\"name\":\"s1\",\"steps\":[{{\"gateway\":\"score\",\"input\":{{\"p\":\"ping\"}},\"expected\":{{\"ok\":true,\"v\":2,\"n\":1}}}}]}}]";

    val host = unwrap(evolve_open(manifest, v1, "edge-constitution", scenarios, "{audit}"));
    assert(evolve_generation(host) == 1);

    val c1 = evolve_call(host, "score", "{{\"p\":\"a\"}}");
    assert(is_some(find(c1, "\"v\":1")));

    // Reject incomplete candidate
    val rej = evolve_propose(host, bad);
    assert(is_some(find(rej, "\"promoted\":false")));
    assert(evolve_generation(host) == 1);

    // Promote valid v2 (improves canary scenario from error 1 -> 0)
    val ok_prop = evolve_propose(host, v2);
    assert(is_some(find(ok_prop, "\"promoted\":true")));
    assert(evolve_generation(host) == 2);

    val c2 = evolve_call(host, "score", "{{\"p\":\"b\"}}");
    assert(is_some(find(c2, "\"v\":2")));
    assert(is_some(find(c2, "\"n\":2")));

    // Verify audit chain directly
    val audit = evolve_audit_verify("{audit}");
    assert(is_some(find(audit, "\"ok\":true")));

    // Roll back to gen 1 carrying live state back
    val rb = evolve_rollback(host);
    assert(is_some(find(rb, "\"rolled_back\":true")));
    assert(evolve_generation(host) == 1);

    val c3 = evolve_call(host, "score", "{{\"p\":\"c\"}}");
    assert(is_some(find(c3, "\"v\":1")));
    assert(is_some(find(c3, "\"n\":3")));

    assert(evolve_close(host) == 0);
    0
}}
"#,
        audit = audit_esc
    );

    let host_file = dir.0.join("host_evolve.iris");
    std::fs::write(&host_file, host_src).unwrap();

    let interp = Command::new(iris_bin())
        .arg(&host_file)
        .args(["--emit", "eval"])
        .env("IRIS_FORCE_INTERP", "1")
        .output()
        .expect("run std.evolve interp");
    assert!(
        interp.status.success(),
        "std.evolve host failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&interp.stdout),
        String::from_utf8_lossy(&interp.stderr)
    );

    // 2. Native standalone binary must fail closed when IRIS_EVOLVE_LIB=none
    let native_probe = dir.0.join("fail_closed.iris");
    std::fs::write(
        &native_probe,
        r#"bring std.evolve

def main() -> i64 effect io, alloc, throw {
    val res = evolve_open("{}", "def main() -> i64 { 0 }", "c", "[]", "audit.jsonl")
    assert(is_err(res))
    0
}
"#,
    )
    .unwrap();
    let exe_ext = if cfg!(windows) { ".exe" } else { "" };
    let native_exe = dir.0.join(format!("fail_closed{exe_ext}"));
    let b = Command::new(iris_bin())
        .args([
            "build",
            &native_probe.to_string_lossy(),
            "-o",
            &native_exe.to_string_lossy(),
        ])
        .output()
        .expect("build fail_closed");
    assert!(b.status.success(), "{}", String::from_utf8_lossy(&b.stderr));
    let r = Command::new(&native_exe)
        .env("IRIS_EVOLVE_LIB", "none")
        .output()
        .expect("run fail_closed");
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));

    // 3. Standalone native compiled binary with iris_evolve_host.dll loaded dynamically
    let target_evolve_lib = Path::new(iris_bin()).with_file_name(if cfg!(windows) {
        "iris_evolve_host.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_evolve_host.dylib"
    } else {
        "libiris_evolve_host.so"
    });
    assert!(
        target_evolve_lib.exists(),
        "missing iris_evolve_host library at {}",
        target_evolve_lib.display()
    );
    let native_host_exe = dir.0.join(format!("host_native{exe_ext}"));
    let b2 = Command::new(iris_bin())
        .args([
            "build",
            &host_file.to_string_lossy(),
            "-o",
            &native_host_exe.to_string_lossy(),
        ])
        .output()
        .expect("build native std.evolve host");
    assert!(
        b2.status.success(),
        "{}",
        String::from_utf8_lossy(&b2.stderr)
    );
    let audit_native = dir.0.join("audit_native.jsonl");
    let _ = std::fs::remove_file(&audit_path);
    let _ = audit_native;
    let r2 = Command::new(&native_host_exe)
        .env("IRIS_EVOLVE_LIB", &target_evolve_lib)
        .output()
        .expect("run native std.evolve host");
    assert!(
        r2.status.success(),
        "native std.evolve host failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&r2.stdout),
        String::from_utf8_lossy(&r2.stderr)
    );
}

#[test]
fn candidate_importing_std_evolve_is_blocked_at_gate2() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; gate2 std.evolve block test skipped");
        return;
    }

    let manifest = ProgramManifest {
        schema: PROGRAM_MANIFEST_SCHEMA.to_owned(),
        program_id: "gate2_test".to_owned(),
        entrypoints: vec![ProgramEntrypoint {
            gateway: "policy".to_owned(),
            symbol: "policy".to_owned(),
            abi: HostAbi::ScalarI64V1,
            concurrency: Default::default(),
        }],
        state: None,
    };
    let _ = manifest;

    let candidate_src = r#"bring std.evolve

def policy(x: i64) -> i64 effect io, alloc {
    val _ = evolve_generation(EvolveHost { handle: 1 })
    x + 1
}

def test_program() -> i64 effect throw {
    assert(1 == 1)
    0
}

def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1)
    transaction_begin()
    list_push(p, 2)
    transaction_rollback()
    assert(list_len(p) == 1)
    0
}
"#;

    let baseline_src = r#"
def policy(x: i64) -> i64 { x }
def test_program() -> i64 effect throw { assert(policy(1) == 1); 0 }
def test_transaction_rollback() -> i64 effect alloc, transaction, throw {
    val p: list<i64> = list(1)
    transaction_begin()
    list_push(p, 2)
    transaction_rollback()
    assert(list_len(p) == 1)
    0
}
"#;
    let base_mod = compile_candidate(baseline_src, "base").unwrap();
    let cand_mod = compile_candidate(candidate_src, "cand").unwrap();
    let coord = EvolutionCoordinator::new(EvolutionPolicy::default()).unwrap();
    coord.install_baseline(&base_mod).unwrap();
    let err = coord
        .evaluate_and_promote(
            candidate_src,
            &cand_mod,
            &[CanaryCase {
                input: 1,
                expected: 2,
            }],
            &iris::evolution::TrustedConstitution::pinned(b"c".to_vec()),
            |_, _| true,
            None,
        )
        .unwrap_err();
    match err {
        EvolutionError::Gate { gate, detail } => {
            assert_eq!(gate, EvolutionGate::LanguageSafety, "{detail}");
        }
        other => panic!("expected Gate 2 LanguageSafety rejection, got: {other:?}"),
    }
}

/// A program that the compiler starts finds the library beside the compiler,
/// whatever folder it is started from (known-issues #295).
#[test]
fn a_program_started_by_the_compiler_finds_the_host_beside_it() {
    let dir = TestDir::new("host_beside_compiler");
    let source = dir.0.join("open.iris");
    std::fs::write(
        &source,
        r#"bring std.evolve

def main() -> i64 {
    when evolve_open("no manifest", "", "", "[]", "audit.jsonl") {
        ok(_) => panic("opened without a manifest"),
        err(why) => println(why),
    }
    0
}
"#,
    )
    .unwrap();
    let output = |host: Option<&str>, args: &[&str]| {
        let mut iris = Command::new(iris_bin());
        iris.args(args).arg(&source).current_dir(&dir.0);
        iris.env_remove("IRIS_EVOLVE_LIB")
            .env_remove("IRIS_HOST_DIR");
        iris.env_remove("IRIS_FORCE_INTERP");
        if let Some(host) = host {
            iris.env("IRIS_EVOLVE_LIB", host);
        }
        let ran = iris.output().expect("run the program");
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        String::from_utf8_lossy(&ran.stdout).into_owned()
    };
    for args in [&["run"][..], &["--emit", "eval"][..]] {
        let found = output(None, args);
        assert!(found.contains("refused the manifest"), "{args:?}: {found}");
        let absent = output(Some("none"), args);
        assert!(absent.contains("was not found"), "{args:?}: {absent}");
    }
}

/// A program of its own gives its host a judge and reports results, in the
/// interpreter and as a native program with the host library.
#[test]
fn a_program_judges_by_the_result_and_undoes_what_got_worse() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; std_evolve test skipped");
        return;
    }
    let dir = TestDir::new("judge");
    let write = |name: &str, text: &str| std::fs::write(dir.0.join(name), text).unwrap();
    write(
        "manifest.json",
        r#"{"schema":"iris-evolution-program/2","program_id":"twice","entrypoints":[{"gateway":"twice","symbol":"twice","abi":"json_v1"}]}"#,
    );
    write(
        "scenarios.json",
        r#"[{"name":"three","steps":[{"gateway":"twice","input":3,"expected":6}]}]"#,
    );
    write(
        "judge.iris",
        r#"bring std.json
record World { n: i64, off: f64, done: bool }
record Ask { gateway: str, input: str }
def begin(seed: i64) -> World { World { n: seed % 1000 + 10, off: 0.0, done: false } }
def observe(w: World) -> Ask { Ask { gateway: "twice", input: to_str(w.n) } }
def number(text: &str) -> i64 { when parse_i64(json_query(text, "")) { some(n) => n, none => 0 } }
def advance(w: World, reply: str) -> World {
    World { n: w.n, off: abs((number(&reply) - 2 * w.n) to f64), done: true }
}
def done(w: World) -> bool { w.done }
def cost(w: World) -> f64 { w.off }
"#,
    );
    for (name, answer) in [
        ("first.iris", "n"),
        ("cheat.iris", "\"6\""),
        ("honest.iris", "to_str(2 * number(n))"),
    ] {
        write(
            name,
            &format!(
                "def number(text: str) -> i64 {{ when parse_i64(text) {{ some(n) => n, none => 0 }} }}\n\
                 def twice(n: str) -> str effect alloc {{ {answer} }}\n\
                 def test_program() -> i64 {{ 0 }}\n\
                 def test_transaction_rollback() -> i64 {{ 0 }}\n"
            ),
        );
    }
    write(
        "judged.iris",
        r#"bring std.evolve

def file(name: str) -> str { unwrap(file_read_all(env_get("PARTS") + "/" + name)) }

def main() -> i64 {
    val audit = env_get("AUDIT")
    val host = unwrap(evolve_open(file("manifest.json"), file("first.iris"), "rules", file("scenarios.json"), audit))
    assert(is_err(evolve_judge(&host, "def begin(seed: i64) -> i64 { seed }", 16)))
    assert(is_err(evolve_judge(&host, file("judge.iris"), 0)))
    assert(evolve_judge(&host, file("judge.iris"), 16) == ok(16))

    val cheat = evolve_try(&host, file("cheat.iris"))
    assert(!cheat.accepted && cheat.gate == "shadow_canary")
    assert(is_some(find(cheat.detail, "tasks it had not seen")))

    for _ in 0..10 { assert(evolve_report(&host, 1.0) == ok(false)) }
    val honest = evolve_try(&host, file("honest.iris"))
    println(honest.detail)
    assert(honest.accepted && honest.generation == 2)
    assert(evolve_ask(&host, "twice", "21") == ok("42"))

    // In service it turns out worse, whatever the trials said.
    var undone = 0
    for _ in 0..12 {
        if evolve_report(&host, 5.0) == ok(true) { undone += 1 }
        if evolve_generation(&host) == 1 { break }
    }
    assert(undone == 1 && evolve_generation(&host) == 1)
    assert(evolve_ask(&host, "twice", "21") == ok("21"))
    assert(is_err(evolve_report(&host, -1.0)))
    assert(is_ok(evolve_audit_count(audit)))
    assert(evolve_close(&host) == 0)
    println("judged")
    0
}
"#,
    );
    let source = dir.0.join("judged.iris");
    let native = dir.0.join(if cfg!(windows) {
        "judged.exe"
    } else {
        "judged"
    });
    let built = Command::new(iris_bin())
        .arg("build")
        .arg(&source)
        .arg("-o")
        .arg(&native)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let mut interpreted = Command::new(iris_bin());
    interpreted
        .args(["--emit", "eval"])
        .arg(&source)
        .env("IRIS_FORCE_INTERP", "1");
    let library = Path::new(iris_bin()).with_file_name(if cfg!(windows) {
        "iris_evolve_host.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_evolve_host.dylib"
    } else {
        "libiris_evolve_host.so"
    });
    let mut compiled = Command::new(&native);
    compiled.env("IRIS_EVOLVE_LIB", library);
    for (name, command) in [("interpreter", &mut interpreted), ("native", &mut compiled)] {
        let audit = dir.0.join(format!("{name}.jsonl"));
        let run = command
            .env("PARTS", &dir.0)
            .env("AUDIT", &audit)
            .output()
            .unwrap();
        assert!(
            run.status.success() && String::from_utf8_lossy(&run.stdout).contains("judged"),
            "{name}:\n{}\n{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let log = std::fs::read_to_string(&audit).unwrap();
        assert!(log.contains("the result got worse"), "{name}: {log}");
    }
}
