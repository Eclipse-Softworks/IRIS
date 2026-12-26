//! Phase 94: Module System — file brings, stdlib brings, visibility, transitive, circular.

use iris::{compile_multi, EmitKind};

// ── 1. bring "file.iris" — public function callable ─────────────────────────

#[test]
fn test_bring_file_pub_function() {
    let utils_src = r#"pub def add_one(x: i64) -> i64 { x + 1 }"#;
    let main_src = r#"
bring "utils.iris"
def f() -> i64 { add_one(41) }
"#;
    let result = compile_multi(
        &[("utils", utils_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "42");
}

// ── 2. Private function from dependency NOT callable ─────────────────────────

#[test]
fn test_bring_file_private_not_visible() {
    let utils_src = r#"def secret(x: i64) -> i64 { x + 100 }"#;
    let main_src = r#"
bring "utils.iris"
def f() -> i64 { secret(0) }
"#;
    let result = compile_multi(
        &[("utils", utils_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    );
    assert!(
        result.is_err(),
        "expected error: private fn should not be visible"
    );
}

// ── 3. pub record from dependency usable as a type ──────────────────────────

#[test]
fn test_bring_file_pub_record() {
    let types_src = r#"pub record Point { x: i64, y: i64 }"#;
    let main_src = r#"
bring "types.iris"
def f() -> i64 {
    val p = Point { x: 3, y: 4 }
    p.x + p.y
}
"#;
    let result = compile_multi(
        &[("types", types_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "7");
}

// ── 4. pub const accessible ─────────────────────────────────────────────────

#[test]
fn test_bring_file_pub_const() {
    let config_src = r#"pub const ANSWER: i64 = 42"#;
    let main_src = r#"
bring "config.iris"
def f() -> i64 { ANSWER }
"#;
    let result = compile_multi(
        &[("config", config_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "42");
}

// ── 5. Transitive bring: A brings B, B brings C — C's pub items in A ────────

#[test]
fn test_bring_transitive() {
    // C defines a helper.
    let c_src = r#"pub def triple(x: i64) -> i64 { x * 3 }"#;
    // B brings C, re-exports via its own pub fn (note: B's bring of C resolves in BFS).
    let b_src = r#"
bring "c.iris"
pub def six_times(x: i64) -> i64 { triple(x) * 2 }
"#;
    // A brings B; should be able to call six_times (and triple if it's pub in C).
    let main_src = r#"
bring "b.iris"
def f() -> i64 { six_times(7) }
"#;
    let result = compile_multi(
        &[("c", c_src), ("b", b_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "42");
}

// ── 6. Circular dependency: file A brings B, B brings A — error or safe stop ─

#[test]
fn test_bring_circular_no_infinite_loop() {
    // compile_multi uses a visited set so circular deps don't loop forever.
    // With circular deps, at least one module just won't see the other's items,
    // but the compilation should either succeed or fail — never loop.
    let a_src = r#"
bring "b.iris"
pub def a_fn() -> i64 { 1 }
"#;
    let b_src = r#"
bring "a.iris"
pub def b_fn() -> i64 { 2 }
"#;
    let main_src = r#"
bring "a.iris"
def f() -> i64 { a_fn() }
"#;
    // Should not hang. May succeed or fail, but must return.
    let _result = compile_multi(
        &[("a", a_src), ("b", b_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    );
    // No assertion on result — just that it terminates.
}

// ── 7. bring std.math — stdlib math module loads and a function is callable ──

#[test]
fn test_bring_stdlib_math() {
    let main_src = r#"
bring std.math
def f() -> i64 { gcd(12, 8) }
"#;
    let result = compile_multi(&[("main", main_src)], "main", EmitKind::Eval).unwrap();
    assert_eq!(result.trim(), "4");
}

// ── 8. bring via actual disk files using FileCompiler ───────────────────────

#[test]
fn test_bring_file_from_disk() {
    use std::io::Write;

    let dir = std::env::temp_dir().join("iris_phase94_test");
    std::fs::create_dir_all(&dir).unwrap();

    // Write a utility file.
    let util_path = dir.join("myutil.iris");
    {
        let mut f = std::fs::File::create(&util_path).unwrap();
        writeln!(f, "pub def mul_ten(x: i64) -> i64 {{ x * 10 }}").unwrap();
    }

    // Write the main file that brings the utility.
    let main_path = dir.join("main94.iris");
    {
        let mut f = std::fs::File::create(&main_path).unwrap();
        writeln!(f, "bring \"myutil.iris\"").unwrap();
        writeln!(f, "def f() -> i64 {{ mul_ten(7) }}").unwrap();
    }

    let result = iris::compile_file(&main_path, EmitKind::Eval).unwrap();
    assert_eq!(result.trim(), "70");
}

// ── Locals shadow a brought module's own functions ──────────────────────────
//
// Merging a module renames its items to `module__name`. That rename used to
// reach every identifier with an item's name, so inside `labels.iris` the
// parameter `label: str` became a reference to the function `label`
// (E0101 "expected 'str' but found 'fn(...) -> str'"). Parameters, `val`s,
// loop variables and pattern bindings now shadow the module's items there,
// as they do everywhere else.

#[test]
fn test_bring_file_locals_shadow_module_functions() {
    let labels_src = r#"
pub def label(code: i64) -> str { if code == 1 { "one" } else { "many" } }
pub def count(xs: list<i64>) -> i64 { list_len(xs) }
pub def tag(label: str) -> str { label + "!" }
pub def total(n: i64) -> i64 {
    val count = n * 2
    var acc = 0
    for label in 0..count { acc = acc + label };
    acc + count
}
pub def pick(o: option<i64>) -> i64 {
    when o {
        some(count) => count + 1,
        none => 0,
    }
}
pub def describe(code: i64) -> str { tag(label(code)) }
// A local that is not a function does not stop a call reaching the module's
// function; a local closure does.
pub def both(label: str) -> str { label + label(1) }
pub def twice(count: (i64) -> i64, x: i64) -> i64 { count(count(x)) }
"#;
    let main_src = r#"
bring "labels.iris"
def f() -> i64 {
    assert(tag("hi") == "hi!");
    assert(describe(1) == "one!");
    assert(total(3) == 21);
    assert(pick(some(4)) == 5);
    assert(both("a") == "aone");
    assert(twice(|v: i64| v * 2, 3) == 12);
    0
}
"#;
    let result = compile_multi(
        &[("labels", labels_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "0");
}

// ── A builtin's name keeps its meaning in modules that do not see a
//    definition of it (known-issues #199) ──────────────────────────────────

#[test]
fn test_builtin_name_defined_in_a_module_does_not_reach_other_modules() {
    // `textlib` defines `split`; `user` brings it and gets it; `other` does
    // not bring it and gets the builtin; std.json's own `split` is the
    // builtin too. Before #199 every module's `split(...)` called textlib's.
    let textlib_src = r#"pub def split(s: str) -> i64 { len(s) + 700 }"#;
    let user_src = r#"
bring "textlib.iris"
pub def through_bring() -> i64 { split("ab") }
"#;
    let other_src = r#"pub def parts() -> i64 { list_len(split("a,b,c", ",")) }"#;
    let main_src = r#"
bring std.json
bring "textlib.iris"
bring "user.iris"
bring "other.iris"
def f() -> i64 {
    assert(split("abc") == 703);
    assert(through_bring() == 702);
    assert(parts() == 3);
    val pairs = json_parse("{\"a\":\"1\",\"b\":\"two\"}");
    assert(json_get(&pairs, "b") == "two");
    0
}
"#;
    let result = compile_multi(
        &[
            ("textlib", textlib_src),
            ("user", user_src),
            ("other", other_src),
            ("main", main_src),
        ],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "0");
}

#[test]
fn test_builtin_name_inside_a_module_closure_means_the_builtin() {
    // The program defines `split`. Code lifted out of a module's functions
    // (closures, closures inside closures, `par for` bodies) belongs to that
    // module and calls the builtin; the program's own closures still call
    // its `split`. Before the fix the closures called the program's.
    let fields_src = r#"
pub def by_closure(s: str) -> i64 {
    val count = |t: str| list_len(split(t, ","))
    count(s)
}
pub def by_nested(s: str) -> i64 {
    val outer = |t: str| {
        val inner = |u: str| list_len(split(u, ";"))
        inner(t) * 10
    }
    outer(s)
}
pub def by_par_for(s: str) -> i64 {
    val total = atomic(0)
    par for i in 0..4 {
        atomic_add(total, list_len(split(s, ",")))
    }
    barrier()
    atomic_load(total)
}
"#;
    let main_src = r#"
bring "fields.iris"
def split(a: i64, b: i64, c: i64) -> i64 { a + b + c }
def f() -> i64 {
    assert(by_closure("a,b,c") == 3);
    assert(by_nested("a;b") == 20);
    assert(by_par_for("a,b,c") == 12);
    val mine = |x: i64| split(x, x, x);
    assert(mine(2) == 6);
    0
}
"#;
    let result = compile_multi(
        &[("fields", fields_src), ("main", main_src)],
        "main",
        EmitKind::Eval,
    )
    .unwrap();
    assert_eq!(result.trim(), "0");
}
