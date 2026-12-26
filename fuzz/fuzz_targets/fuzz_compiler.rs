//! Fuzz target: Full compiler pipeline
//!
//! Runs the entire compile pipeline (lex → parse → lower → passes → codegen)
//! on arbitrary input. No stage should ever panic — errors are expected and
//! must be returned cleanly.
//!
//! Run with `cargo fuzz` (nightly).  On stable CI, `fn main` smoke-tests the
//! corpus directory instead.

#![cfg_attr(fuzzing, no_main)]

#[cfg(fuzzing)]
use libfuzzer_sys::fuzz_target;

pub(crate) fn run(data: &[u8]) {
    let Ok(src) = std::str::from_utf8(data) else { return };
    let (mut ast, errors) = iris::compile_with_recovery(src);
    // Run the real compiler pipeline, including borrow checking and drop
    // elaboration. Never run a generated program or resolve external modules.
    if errors.is_empty() {
        if let Ok(module) = iris::compile_ast_to_module(&mut ast, "fuzz", None) {
            let _ = iris::codegen::printer::emit_ir_text(&module);
        }
    }
}

#[cfg(fuzzing)]
fuzz_target!(|data: &[u8]| {
    run(data);
});

#[cfg(not(fuzzing))]
fn main() {
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
    let mut count = 0usize;
    if let Ok(entries) = std::fs::read_dir(&corpus) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("iris") {
                if let Ok(data) = std::fs::read(&path) {
                    run(&data);
                    count += 1;
                }
            }
        }
    }
    println!("fuzz_compiler: smoke-tested {} corpus files", count);
}
