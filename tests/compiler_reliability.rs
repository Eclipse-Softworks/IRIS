//! Reuse a module name concurrently and after a failed compilation. Compare
//! each result with a Rust calculation independent of either IRIS backend.
use iris::compile_to_module;
use iris::interp::{eval_function_in_module, IrValue};
use std::thread;

fn exercise(case: i64) {
    let bad = "def main() -> &mut i64 { var local = 1; &mut local }";
    let Err(err) = compile_to_module(bad, "reused") else {
        panic!("case {case}: local borrow escaped");
    };
    assert_eq!(err.diagnostic_code(), "E0515", "case {case}: {err}");

    let count = 1 + case % 35;
    let scale = 1 + case % 11;
    let source = format!(
        r#"def main() -> i64 {{
            val values: list<i64> = list()
            for i in 0..{count} {{
                list_push(values, i * {scale} + {case})
            }}
            var total = 0
            for i in 0..list_len(values) {{
                val x = list_get(values, i)
                if x % 2 == 0 {{ total = total + x }} else {{ total = total - x }}
            }}
            return total
        }}"#
    );
    let expected: i64 = (0..count)
        .map(|i| i * scale + case)
        .map(|x| if x % 2 == 0 { x } else { -x })
        .sum();
    let module = compile_to_module(&source, "reused")
        .unwrap_or_else(|e| panic!("case {case}: {e}\n{source}"));
    let main = module
        .functions()
        .iter()
        .find(|f| f.name == "main")
        .unwrap();
    let actual = eval_function_in_module(&module, main, &[]).expect("execute main");
    assert!(
        matches!(actual.as_slice(), [IrValue::I64(n)] if *n == expected),
        "case {case}: expected {expected}, got {actual:?}\n{source}"
    );
}

#[test]
fn parallel_compilations_recover_after_rejected_input() {
    let rounds: i64 = std::env::var("IRIS_RELIABILITY_ROUNDS")
        .map(|s| s.parse().expect("invalid IRIS_RELIABILITY_ROUNDS"))
        .unwrap_or(12);
    assert!((1..=100_000).contains(&rounds));
    let workers = 4;
    let handles: Vec<_> = (0..workers)
        .map(|worker| {
            thread::Builder::new()
                .stack_size(16 << 20)
                .spawn(move || {
                    for i in 0..rounds {
                        exercise(i * workers + worker);
                    }
                })
                .unwrap()
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    eprintln!(
        "checked {} valid results and {} diagnostics",
        workers * rounds,
        workers * rounds
    );
}
