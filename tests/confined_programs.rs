//! Programs that nobody has looked at: `std.reflect`'s confined runner, edits by
//! name with `std.meta`, and stores and commits that must not lose anything.

use std::path::{Path, PathBuf};
use std::process::Command;

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("iris_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(dir: &Path, name: &str, source: &str, interpreted: bool) -> String {
    let file = dir.join(name);
    std::fs::write(&file, source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_iris"));
    command.arg(&file).args(["--emit", "eval"]).current_dir(dir);
    command.env_remove("IRIS_FORCE_INTERP");
    // 100 commits wait for the disk about 1,000 times, and on a slow or busy
    // one that took longer than the usual 15 seconds.
    command.env("IRIS_NATIVE_TIMEOUT", "180");
    if interpreted {
        command.env("IRIS_FORCE_INTERP", "1");
    }
    let output = command.output().expect("run iris");
    let text = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "{name} (interpreted: {interpreted}) failed:\n{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}

fn compute(source: &str) -> Result<String, String> {
    iris::meta::compute(source, 300_000)
}

#[test]
fn a_confined_program_computes() {
    for (source, value) in [
        (
            "def main() -> i64 { var s = 0; for i in 0..10 { s = s + i }; s }",
            "45",
        ),
        (
            "def f(g: |i64| -> i64) -> i64 { g(5) }\ndef main() -> i64 { f(|v: i64| v * 3) }",
            "15",
        ),
        ("bring std.math\ndef main() -> i64 { gcd(12, 18) }", "6"),
        ("def main() -> str { \"a\" + \"b\" }", "ab"),
        ("var n: i64 = 4\ndef main() -> i64 { n = n + 1\n n }", "5"),
    ] {
        assert_eq!(compute(source).as_deref(), Ok(value), "{source}");
    }
}

/// Each module has its own state: one that lay at the address of an earlier one
/// used to count as initialised already.
#[test]
fn the_state_of_one_program_is_not_the_next_ones() {
    for round in 0..20 {
        let whole = compute(&format!(
            "var a: i64 = {round}\ndef main() -> i64 {{ a = a + 1\n a }}"
        ));
        assert_eq!(whole, Ok((round + 1).to_string()));
        let text = compute(&format!(
            "var b: str = \"x{round}\"\ndef main() -> str {{ b }}"
        ));
        assert_eq!(text, Ok(format!("x{round}")));
    }
}

#[test]
fn a_confined_program_reaches_nothing_else() {
    for source in [
        "def main() -> i64 { println(\"x\")\n 1 }",
        "bring std.fs\ndef main() -> str { when read_text(\"a\") { ok(t) => t, err(e) => e } }",
        "bring std.fs\ndef main() -> bool { is_ok(write_text(\"a\", \"b\")) }",
        "bring std.time\ndef main() -> i64 { now_ms() }",
        "bring std.net\ndef main() -> i64 { tcp_connect(\"localhost\", 1) }",
        "def main() -> i64 { random_range(0, 5) }",
        "extern def system(s: str) -> i64\ndef main() -> i64 { system(\"dir\") }",
        "def main() -> i64 { val f = |x: i64| { println(\"x\")\n x }\n f(1) }",
        // Before `main`: the first value of the state.
        "var a: i64 = b()\ndef b() -> i64 { println(\"x\")\n 1 }\ndef main() -> i64 { a }",
        "trait T { def go(self: &Self) -> i64 }\nrecord R { x: i64 }\nimpl T for R { def go(self: &R) -> i64 { println(\"x\")\n self.x } }\ndef call(t: &dyn T) -> i64 { t.go() }\ndef main() -> i64 { call(R { x: 1 }) }",
        "record R { x: i64 }\nimpl Drop for R { def drop(self: R) -> i64 { println(\"x\")\n 0 } }\ndef main() -> i64 { val r = R { x: 1 }\n r.x }",
        "def main() -> i64 { val c: chan<i64> = channel()\n spawn { send(c, 1) }\n recv(c) }",
        "bring std.reflect\ndef main() -> str { when reflect_eval(\"def main() -> i64 { 1 }\") { ok(v) => v, err(e) => e } }",
    ] {
        let refusal = compute(source).expect_err(source);
        assert!(refusal.contains("it may only compute"), "{source}: {refusal}");
    }
    let file = compute("bring \"x.iris\"\ndef main() -> i64 { 1 }").unwrap_err();
    assert!(file.contains("not permitted"), "{file}");
}

/// The limit is for the whole run: the steps of every call count together.
#[test]
fn a_confined_program_ends() {
    for source in [
        "def main() -> i64 { var i = 0; loop { i = (i + 1) % 7 }; i }",
        "def inner() -> i64 { var s = 0; for i in 0..20000 { s = s + 1 }; s }\ndef main() -> i64 { var t = 0; for i in 0..20000 { t = t + inner() }; t }",
        "def spin() -> i64 { var i = 0; loop { i = (i + 1) % 7 }; i }\ndef main() -> i64 { var n = 0; loop { try { n = spin() } catch e { n = 1 } }; n }",
        "const def spin() -> i64 { var i = 0; while i < 10 { i = i * 1 }; i }\nconst X: i64 = spin()\ndef main() -> i64 { X }",
        "def f(n: i64) -> i64 { 1 + f(n + 1) }\ndef main() -> i64 { f(0) }",
    ] {
        assert!(compute(source).is_err(), "{source}");
    }
}

#[test]
fn reflection_and_edits_by_name_from_a_program() {
    let dir = TestDir::new("reflect_edits");
    let source = r##"bring std.reflect
bring std.meta
def main() -> i64 {
    val twice = "def twice(x: i64) -> i64 { 2 * x }"
    assert(unwrap(reflect_call(twice, "twice(21)", 10000)) == "42")
    assert(unwrap(reflect_compute(twice + "\ndef main() -> i64 { twice(4) + 1 }", 10000)) == "9")
    assert(is_err(reflect_compute("def main() -> str { getenv(\"PATH\") }", 10000)))
    assert(unwrap(reflect_call_f64("", "0.5 * 3.0", 10000)) == 1.5)
    assert(is_err(reflect_call(twice, "twice(\"a\")", 10000)))
    val examples = [("twice(1)", "2"), ("twice(4)", "8"), ("twice(5)", "11"), ("twice(0)", "0")]
    assert(reflect_score(twice, examples, 10000) == 0.75 && reflect_score("def", examples, 10000) == 0.0)

    val source = "bring std.math\nrecord P { x: i64, y: f64 }\nchoice C { A, B(i64) }\n/// Doubles.\npub def twice(v: i64) -> i64 { v * 2 }\n\ndef main() -> i64 { gcd(twice(4), 6) }\n"
    val program = MetaProgram { source: source.clone() }
    val report = unwrap(meta_report(program))
    assert(report.valid && len(report.errors) == 0 && len(report.functions) == 2)
    val f = report.functions[0]
    assert(f.name == "twice" && f.public && f.returns == "i64" && f.parameters[0].0 == "v" && f.parameters[0].1 == "i64")
    assert(report.records[0].name == "P" && report.records[0].parts[1].0 == "y" && report.choices[0].parts[1].0 == "B")
    assert(unwrap(meta_function_source(program, "twice")) == "pub def twice(v: i64) -> i64 { v * 2 }")
    val changed = unwrap(meta_replace_function(program, "twice", "pub def twice(v: i64) -> i64 { v + v }"))
    assert(changed.source == source.replace("v * 2", "v + v"))
    assert(is_err(meta_replace_function(program, "twice", "pub def twice(v: i64) -> i64 { nope }")))
    assert(is_err(meta_replace_function(program, "gone", "def gone() -> i64 { 1 }")))
    val more = unwrap(meta_add(program, "def more() -> i64 { 1 }"))
    assert(unwrap(meta_function_source(more, "more")) == "def more() -> i64 { 1 }")
    val broken = unwrap(meta_errors(MetaProgram { source: "def main() -> i64 { nope }" }))
    assert(len(broken) == 1 && is_some(find(broken[0], "nope")))
    0
}
"##;
    run(&dir.0, "reflect.iris", source, true);
}

/// Four threads that commit in one folder at the same time. Their journals once
/// had the same names, since each thread counted for itself.
#[test]
fn threads_commit_in_one_folder_without_loss() {
    let dir = TestDir::new("commits");
    let source = r#"def worker(id: i64, done: chan<i64>) -> i64 effect fs, alloc, transaction, spawn, throw {
    var good = 0
    for i in 0..25 {
        transaction_begin()
        file_write_all("a" + to_str(id) + ".txt", to_str(i))
        file_write_all("b" + to_str(id) + ".txt", to_str(i))
        if transaction_commit() == 1 { good = good + 1 }
    }
    send(done, good)
    0
}
def main() -> i64 {
    val done: chan<i64> = channel()
    for id in 0..4 { spawn { worker(id, done) } }
    var all = 0
    for _ in 0..4 { all = all + recv(done) }
    assert(all == 100, to_str(all))
    for id in 0..4 {
        assert(unwrap(file_read_all("a" + to_str(id) + ".txt")) == "24" && unwrap(file_read_all("b" + to_str(id) + ".txt")) == "24")
    }
    0
}
"#;
    for interpreted in [false, true] {
        run(&dir.0, "commits.iris", source, interpreted);
        let left: Vec<String> = std::fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".txt") && !name.ends_with(".iris"))
            .collect();
        assert!(left.is_empty(), "left behind: {left:?}");
    }
}

/// A search index, an editor or a virus check has a new file open for a moment.
#[cfg(windows)]
#[test]
fn a_file_that_is_open_elsewhere_is_replaced_as_soon_as_it_is_free() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::Duration;
    let dir = TestDir::new("held");
    let source = "bring std.kv\n\ndef main() -> i64 {\n    \
                  assert(kv_write_file(\"started.txt\", \"yes\"))\n    \
                  println(kv_write_file(\"held.txt\", \"new\"))\n    return 0\n}\n";
    for interpreted in [false, true] {
        let (held, started) = (dir.0.join("held.txt"), dir.0.join("started.txt"));
        std::fs::write(&held, "old").unwrap();
        // Others may read it, but not replace it.
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&held)
            .unwrap();
        let signal = started.clone();
        let free = std::thread::spawn(move || {
            while !signal.exists() {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(500));
            drop(open);
        });
        assert!(run(&dir.0, "held.iris", source, interpreted).starts_with("true"));
        free.join().unwrap();
        assert_eq!(std::fs::read_to_string(&held).unwrap(), "new");
        std::fs::remove_file(&started).unwrap();
    }
}

/// Another program holds the file: a store that cannot be read is not an empty
/// one, and `kv_set` once wrote a file with the new key alone.
#[cfg(windows)]
#[test]
fn a_store_that_cannot_be_read_is_left_alone() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = TestDir::new("kv_locked");
    let source = "bring std.kv\ndef main() -> i64 {\n    println(to_str(kv_set(\"s.kv\", \"c\", \"3\")) + \" \" + to_str(kv_delete(\"s.kv\", \"a\")))\n    0\n}\n";
    for interpreted in [false, true] {
        let store = dir.0.join("s.kv");
        std::fs::write(&store, "a=1\nb=2\n").unwrap();
        {
            let _held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&store)
                .unwrap();
            let said = run(&dir.0, "kv.iris", source, interpreted);
            assert!(said.starts_with("false false"), "{said}");
        }
        assert_eq!(std::fs::read_to_string(&store).unwrap(), "a=1\nb=2\n");
        let said = run(&dir.0, "kv.iris", source, interpreted);
        assert!(said.starts_with("true true"), "{said}");
        let now = std::fs::read_to_string(&store).unwrap();
        assert!(
            now.contains("b=2") && now.contains("c=3") && !now.contains("a=1"),
            "{now}"
        );
    }
}

#[test]
fn a_program_searches_for_a_better_one() {
    if !iris::codegen::llvm_orc::is_orc_jit_available() {
        eprintln!("LLVM ORC unavailable; the search is skipped");
        return;
    }
    let dir = TestDir::new("evolve_search");
    let source = r##"bring std.evolve
def main() -> i64 {
    val manifest = "{\"schema\":\"iris-evolution-program/2\",\"program_id\":\"gain\",\"entrypoints\":[{\"gateway\":\"score\",\"symbol\":\"score\",\"abi\":\"json_v1\"}]}"
    val template = "var n: i64 = 0\ndef score(req: str) -> str effect alloc {\n    n = n + 1;\n    \"{\\\"v\\\":\" + to_str({0} * 10.0 + {1}) + \"}\"\n}\ndef test_program() -> i64 effect alloc, throw {\n    assert(len(score(\"ping\")) > 0);\n    0\n}\ndef test_transaction_rollback() -> i64 effect alloc, transaction, throw {\n    val p: list<i64> = list(1);\n    transaction_begin();\n    list_push(p, 2);\n    transaction_rollback();\n    assert(list_len(p) == 1);\n    0\n}\n"
    val scenarios = "[{\"name\":\"s1\",\"steps\":[{\"gateway\":\"score\",\"input\":{\"p\":\"ping\"},\"expected\":{\"v\":42}}]}]"
    val host = unwrap(evolve_open(manifest, evolve_fill(template, [1.0, 0.0]), "text", scenarios, "audit.jsonl"))
    assert(unwrap(evolve_ask(host, "score", "{}")) == "{\"v\":10}")
    assert(is_err(evolve_ask(host, "nothing", "{}")))
    val bad = evolve_try(host, "def score(req: str) -> str { req }")
    assert(!bad.accepted && bad.generation == 1 && bad.gate == "language_safety" && bad.detail != "")
    // Each call is short, all of them together are not: the gates give up.
    val slow = template.replace("assert(len(score(\"ping\")) > 0);", "var t = 0; for i in 0..100000 { t = t + slow() }; assert(t > 0);")
    val endless = evolve_try(host, evolve_fill(slow, [4.0, 2.0]) + "def slow() -> i64 { var s = 0; for i in 0..100000 { s = s + 1 }; s }\n")
    assert(!endless.accepted && is_some(find(endless.detail, "steps")), endless.detail)
    // The search sees why the one before was refused.
    val seen: list<str> = list()
    val tries: list<list<f64>> = [[0.0, 0.0], [2.0, 1.0], [4.0, 2.0]]
    val outcomes = evolve_search(host, 6, |i: i64, last: EvolveOutcome| {
        list_push(seen, last.gate)
        evolve_fill(template, tries[i])
    })
    assert(len(outcomes) == 2 && !outcomes[0].accepted && outcomes[1].accepted && outcomes[1].generation == 2)
    assert(join(seen, " ") == " shadow_canary", join(seen, " "))
    assert(unwrap(evolve_ask(host, "score", "{}")) == "{\"v\":21}")
    assert(unwrap(evolve_undo(host)) == 1 && is_err(evolve_undo(host)))
    assert(unwrap(evolve_audit_count("audit.jsonl")) > 5)
    evolve_close(host)
    0
}
"##;
    run(&dir.0, "evolve.iris", source, true);
}
