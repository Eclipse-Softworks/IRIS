//! Assertion-backed tests for the in-process LLVM ORC backend.

use iris::codegen::llvm_orc::{is_orc_jit_available, JitValue, OrcJitEngine};
use iris::compile_to_module;

#[test]
fn executes_i64_functions_in_process() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; capability test skipped");
        return;
    }

    let module = compile_to_module(
        "def answer() -> i64 { 6 * 7 }\ndef inc(x: i64) -> i64 { x + 1 }",
        "orc_scalar",
    )
    .expect("compile IRIS module");
    let engine = OrcJitEngine::new().expect("create ORC session");
    let loaded = engine.load_module(&module).expect("load ORC module");

    assert_eq!(loaded.call_i64_0("answer").expect("call answer"), 42);
    assert_eq!(loaded.call_i64_1("inc", 41).expect("call inc"), 42);
}

#[test]
fn resolves_checked_arithmetic_collections_and_strings_from_the_linked_runtime() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; capability test skipped");
        return;
    }

    let module = compile_to_module(
        r#"
def collection_size() -> i64 {
    val values: list<i64> = list()
    push(values, 40 + 2);
    list_len(values)
}

def greeting() -> str { "hello from ORC" }
"#,
        "orc_runtime",
    )
    .expect("compile runtime-backed module");
    let engine = OrcJitEngine::new().expect("create ORC session");
    let loaded = engine
        .load_module(&module)
        .expect("load runtime-backed module");

    assert_eq!(
        loaded
            .call_i64_0("collection_size")
            .expect("call collection_size"),
        1
    );
    assert_eq!(
        loaded.call_zero_arg("greeting").expect("call greeting"),
        JitValue::Str("hello from ORC".into())
    );
}

#[test]
fn resource_tracker_allows_a_removed_symbol_to_be_reloaded() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; capability test skipped");
        return;
    }

    let engine = OrcJitEngine::new().expect("create ORC session");
    let first = compile_to_module("def value() -> i64 { 1 }", "generation_one")
        .expect("compile first generation");
    {
        let loaded = engine.load_module(&first).expect("load first generation");
        assert_eq!(loaded.call_i64_0("value").expect("call first value"), 1);
    }

    let second = compile_to_module("def value() -> i64 { 2 }", "generation_two")
        .expect("compile second generation");
    let loaded = engine
        .load_module(&second)
        .expect("reload symbol after resource removal");
    assert_eq!(loaded.call_i64_0("value").expect("call second value"), 2);
}

/// LLVM turns some arithmetic into calls of C functions, which an executable
/// gets from a library at link time and the JIT must find in the process:
/// `sin(x)` with `cos(x)` became `sincos`, which it did not find on Windows.
#[test]
fn the_jit_finds_every_function_that_arithmetic_calls() {
    if !is_orc_jit_available() {
        eprintln!("LLVM ORC is unavailable; capability test skipped");
        return;
    }
    let engine = OrcJitEngine::new().expect("create ORC session");
    let mut wrong = Vec::new();
    let cases: &[(&str, f64)] = &[
        ("sin(x) + 2.0 * cos(x)", 1.3f64.sin() + 2.0 * 1.3f64.cos()),
        ("sin(x) / cos(x) + tan(x)", 2.0 * 1.3f64.tan()),
        (
            "exp(x) + exp(x * 0.6931471805599453)",
            1.3f64.exp() + 1.3f64.exp2(),
        ),
        (
            "log(x) + sqrt(x) + abs(0.0 - x)",
            1.3f64.ln() + 1.3f64.sqrt() + 1.3,
        ),
        (
            "pow(x, 2.0) + pow(x, 0.5) + pow(2.0, x) + pow(10.0, x)",
            1.3f64.powi(2) + 1.3f64.sqrt() + 1.3f64.exp2() + 10f64.powf(1.3),
        ),
        ("round(x) + floor(x) + ceil(x)", 4.0),
        ("x % 0.4 + min(x, 1.0) + max(x, 2.0)", 1.3f64 % 0.4 + 3.0),
    ];
    for (index, (body, expected)) in cases.iter().enumerate() {
        let source = format!("def f(x: f64) -> f64 {{ {body} }}\n");
        let module = compile_to_module(&source, &format!("orc_math_{index}"))
            .unwrap_or_else(|error| panic!("{body}: {error}"));
        match engine
            .load_module(&module)
            .and_then(|loaded| loaded.call_f64_1("f", 1.3))
        {
            Ok(value) if (value - expected).abs() < 1e-12 * expected.abs().max(1.0) => {}
            other => wrong.push(format!("{body}: {other:?}, expected {expected}")),
        }
    }
    let module = compile_to_module(
        "def g(x: f32) -> f32 { (sin(x to f64) + cos(x to f64)) to f32 }\ndef f(x: f64) -> f64 { g(x to f32) to f64 }\n",
        "orc_math_f32",
    )
    .expect("compile the f32 case");
    match engine
        .load_module(&module)
        .and_then(|loaded| loaded.call_f64_1("f", 1.3))
    {
        Ok(value) if (value - (1.3f64.sin() + 1.3f64.cos())).abs() < 1e-6 => {}
        other => wrong.push(format!("f32: {other:?}")),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
