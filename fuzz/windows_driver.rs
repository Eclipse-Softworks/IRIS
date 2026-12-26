//! Entry point for the LLVM installation's libFuzzer on x64 Windows.
//! The same target functions are used by cargo-fuzz on other hosts.
#![no_main]

#[cfg(lexer)]
#[path = "fuzz_targets/fuzz_lexer.rs"]
mod target;
#[cfg(parser)]
#[path = "fuzz_targets/fuzz_parser.rs"]
mod target;
#[cfg(lowerer)]
#[path = "fuzz_targets/fuzz_lowerer.rs"]
mod target;
#[cfg(compiler)]
#[path = "fuzz_targets/fuzz_compiler.rs"]
mod target;

/// # Safety
/// libFuzzer supplies a valid buffer of `size` bytes for this callback only.
#[no_mangle]
pub unsafe extern "C" fn LLVMFuzzerTestOneInput(data: *const u8, size: usize) -> i32 {
    if !data.is_null() {
        // SAFETY: the buffer is owned by the fuzzer for the duration of this call.
        target::run(unsafe { std::slice::from_raw_parts(data, size) });
    }
    0
}
