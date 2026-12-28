//! Phase 35 integration tests: global constants (`const` declarations).
//!
//! `const NAME = expr` defines a module-level constant that is inlined
//! (as a compile-time value) at every use within functions.

#![allow(clippy::approx_constant)]

use iris::{compile, EmitKind};

// ---------------------------------------------------------------------------
// 1. Simple integer constant is accessible inside a function
// ---------------------------------------------------------------------------
#[test]
fn test_const_int_eval() {
    let src = r#"
const ANSWER = 42

def f() -> i64 {
    ANSWER
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "42", "ANSWER should be 42, got: {}", out.trim());
}

// ---------------------------------------------------------------------------
// 2. Float constant is accessible
// ---------------------------------------------------------------------------
#[test]
fn test_const_float_eval() {
    let src = r#"
const PI = 3.14159

def f() -> f64 {
    PI
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    let v: f64 = out.trim().parse().expect("should parse as f64");
    assert!(
        (v - 3.14159).abs() < 1e-5,
        "PI should be ~3.14159, got: {}",
        v
    );
}

// ---------------------------------------------------------------------------
// 3. Constant used in arithmetic expression
// ---------------------------------------------------------------------------
#[test]
fn test_const_in_expr() {
    let src = r#"
const BASE = 10

def f() -> i64 {
    BASE * 2 + 5
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "25", "BASE*2+5 = 25, got: {}", out.trim());
}

// ---------------------------------------------------------------------------
// 4. Multiple constants
// ---------------------------------------------------------------------------
#[test]
fn test_multiple_consts() {
    let src = r#"
const A = 3
const B = 4

def f() -> i64 {
    A + B
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "7", "3 + 4 = 7, got: {}", out.trim());
}

// ---------------------------------------------------------------------------
// 5. Constant used as function argument
// ---------------------------------------------------------------------------
#[test]
fn test_const_as_arg() {
    let src = r#"
const SIZE = 100

def double(x: i64) -> i64 { x * 2 }

def f() -> i64 {
    double(SIZE)
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "200", "double(SIZE) = 200, got: {}", out.trim());
}

// ---------------------------------------------------------------------------
// 6. Constant with type annotation
// ---------------------------------------------------------------------------
#[test]
fn test_const_with_type_annotation() {
    let src = r#"
const LIMIT: i64 = 99

def f() -> i64 {
    LIMIT
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "99", "LIMIT should be 99, got: {}", out.trim());
}

// ---------------------------------------------------------------------------
// 7. String constant
// ---------------------------------------------------------------------------
#[test]
fn test_const_string() {
    let src = r#"
const GREETING = "hello"

def f() -> str {
    GREETING
}
"#;
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert!(
        out.contains("hello"),
        "GREETING should contain 'hello', got: {}",
        out.trim()
    );
}

// ---------------------------------------------------------------------------
// 8. Constant appears in IR (not folded away by name)
// ---------------------------------------------------------------------------
#[test]
fn test_const_compiles_to_ir() {
    let src = r#"
const MAGIC = 7

def f() -> i64 {
    MAGIC
}
"#;
    // Just verify it compiles without error.
    compile(src, "test", EmitKind::Ir).expect("const should compile");
}

// ---------------------------------------------------------------------------
// 9. A list or a map is made only in the functions that read it
// ---------------------------------------------------------------------------

/// The functions of the program that call one of `makers`, in order.
fn functions_that_make(src: &str, makers: &[&str]) -> Vec<String> {
    let llvm = compile(src, "test", EmitKind::Llvm).expect("should compile");
    let mut current = String::new();
    let mut found = Vec::new();
    for line in llvm.lines() {
        if let Some(rest) = line.strip_prefix("define ") {
            let name = rest.split('@').nth(1).and_then(|n| n.split('(').next());
            current = name.unwrap_or_default().trim_matches('"').to_string();
        }
        let makes = makers.iter().any(|m| line.contains(&format!("@{m}(")));
        if makes && line.contains("call ") && !found.contains(&current) {
            found.push(current.clone());
        }
    }
    found.sort();
    found
}

#[test]
fn an_unused_list_constant_is_made_nowhere() {
    let fib = r#"
def fib(n: i64) -> i64 { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }
def main() -> i64 { fib(10) }
"#;
    let makers = ["iris_list_new", "iris_map_new"];
    assert!(functions_that_make(fib, &makers).is_empty());
    for unused in [
        "const N: list<i64> = [1, 2, 3]",
        "const N: map<str, i64> = { \"a\": 1 }",
        "const N: list<list<i64>> = [[1], [2, 3]]",
        "record R { xs: list<i64> }\nconst N: R = R { xs: [1, 2] }",
        "const M: list<i64> = [1]\nconst N: i64 = len(M)",
    ] {
        let made = functions_that_make(&format!("{unused}\n{fib}"), &makers);
        assert!(made.is_empty(), "{unused}: made in {made:?}");
    }
}

#[test]
fn a_list_constant_is_made_where_it_is_read() {
    let src = r#"
const N: list<i64> = [1, 2, 3]
const LENGTH: i64 = len(N)
def reads() -> i64 { len(N) }
def through_another() -> i64 { LENGTH }
def in_a_default(xs: list<i64> = N) -> i64 { len(xs) }
def leaves_it_out() -> i64 { in_a_default() }
def of_a_parameter(N: i64) -> i64 { N }
def of_a_variable() -> i64 { val N = 4; N }
def asserts() -> i64 { static_assert(len(N) == 3); 1 }
def main() -> i64 {
    reads() + through_another() + leaves_it_out() + of_a_parameter(1) + of_a_variable() + asserts()
}
"#;
    let mut made = functions_that_make(src, &["iris_list_new"]);
    // The functions it calls may be a part of it.
    made.retain(|name| name != "main");
    assert_eq!(made, ["leaves_it_out", "reads", "through_another"]);
    let out = compile(src, "test", EmitKind::Eval).expect("should eval");
    assert_eq!(out.trim(), "15");
}
