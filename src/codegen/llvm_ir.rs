//! Complete LLVM IR backend for IRIS.
//!
//! Phase 49 — enhanced over the text stub with:
//!
//! - Named LLVM struct type declarations (`%Name = type { ... }`) at module level.
//! - Fixed-size scalar arrays lowered to `[N x T]` LLVM array types + `alloca`.
//! - Properly typed user-defined function call signatures (not opaque `ptr`).
//! - GEP-based struct field and array element access for inline scalar paths.
//! - `nounwind` / `willreturn` function attributes on pure functions.
//! - Enum tag comparisons lowered to `icmp eq i64`.
//! - Typed `AllocArray` → `alloca [N x T]` with initialiser stores for scalar elems.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;

use crate::codegen::debug_info::{DEBUG_LOC_MARKER, DEBUG_VAR_MARKER};
use crate::error::CodegenError;
use crate::ir::block::BlockId;
use crate::ir::function::IrFunction;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp, TensorOp};
use crate::ir::module::IrModule;
use crate::ir::types::{DType, IrType, KeyOrder, TraitMethodSig};
use crate::ir::value::ValueId;
use crate::pass::derive_ops::MAP_NOTE_KEY;
use crate::pass::owned_drops::{DYN_DROP, DYN_DROP_FN};

use super::llvm_opt_passes::*;
use super::llvm_runtime_decls::{emit_checked_helpers, emit_runtime_declares, IntKind};
use super::tape_regions::TapeRegions;

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Phase 101: Cross-platform target support
// ---------------------------------------------------------------------------

/// Maps a user-friendly preset name to an LLVM target triple.
/// Returns `None` for unknown presets.
pub fn target_preset_to_triple(preset: &str) -> Option<&'static str> {
    match preset {
        "linux-x64" => Some("x86_64-unknown-linux-gnu"),
        "linux-arm64" => Some("aarch64-unknown-linux-gnu"),
        // macOS 11 is the first Apple Silicon release and remains a sensible
        // deployment floor for both architectures. Encoding the CI host's OS
        // version here produced binaries that could not launch on older
        // supported runners (notably the macOS 13 x86_64 native-smoke host).
        "macos-x64" => Some("x86_64-apple-macosx11.0"),
        "macos-arm64" => Some("aarch64-apple-macosx11.0"),
        "windows-x64" => Some("x86_64-pc-windows-gnu"),
        "windows-arm64" => Some("aarch64-pc-windows-gnu"),
        "riscv64-linux" => Some("riscv64gc-unknown-linux-gnu"),
        "cortex-m4f" => Some("thumbv7em-none-eabihf"),
        "cortex-m33" => Some("thumbv8m.main-none-eabihf"),
        "esp32-c3" => Some("riscv32-unknown-none-elf"),
        "esp32" | "esp32-xtensa" => Some("xtensa-esp32-none-elf"),
        "arduino-uno" | "uno" | "atmega328p" => Some("avr-unknown-unknown"),
        "wasm32-wasi" | "wasm32" | "wasm" => Some("wasm32-wasip1"),
        "wasm32-unknown" => Some("wasm32-unknown-unknown"),
        _ => None,
    }
}

/// Returns the LLVM data layout string for a given target triple.
pub fn target_data_layout(triple: &str) -> &'static str {
    if triple.starts_with("avr") {
        "e-P1-p:16:8-i8:8-i16:8-i32:8-i64:8-f32:8-f64:8-n8-a:8"
    } else if triple.starts_with("wasm32") {
        "e-m:e-p:32:32-p10:8:8-p20:8:8-i64:64-i128:128-n32:64-S128-ni:1:10:20"
    } else if triple.starts_with("aarch64-apple") || triple.starts_with("arm64-apple") {
        "e-m:o-i64:64-i128:128-n32:64-S128"
    } else if triple.starts_with("x86_64-apple") {
        "e-m:o-p270:32:32-p271:32:32-p272:64:64-i64:64-f80:128-n8:16:32:64-S128"
    } else if triple.starts_with("aarch64") {
        "e-m:e-i8:8:32-i16:16:32-i64:64-i128:128-n32:64-S128"
    } else if triple.starts_with("thumb") || triple.starts_with("arm") {
        "e-m:e-p:32:32-i64:64-v128:64:128-a:0:32-n32-S64"
    } else if triple.starts_with("riscv32") {
        "e-m:e-p:32:32-i64:64-n32-S128"
    } else if triple.starts_with("riscv64") {
        "e-m:e-p:64:64-i64:64-i128:128-n32:64-S128"
    } else if triple.starts_with("xtensa") {
        "e-m:e-p:32:32-i8:8:32-i16:16:32-i64:64-n32"
    } else {
        // x86_64 (linux, windows, macos)
        "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-f80:128-n8:16:32:64-S128"
    }
}

/// Returns the default LLVM target triple for the host toolchain used by IRIS.
pub fn native_target_triple() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-gnu"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "aarch64-pc-windows-gnu"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-macosx11.0"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-macosx11.0"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "riscv64"))]
    {
        "riscv64gc-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(
            target_os = "windows",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            )
        )
    )))]
    {
        "x86_64-unknown-linux-gnu"
    }
}

/// Emits complete LLVM IR for all functions in the module.
///
/// Improvements over `emit_llvm_stub`:
/// 1. Named struct type declarations.
/// 2. Fixed scalar arrays use `[N x T]` + `alloca`.
/// 3. User function calls use real typed signatures.
/// 4. GEP-based inline struct/array access.
pub fn emit_llvm_ir(module: &IrModule) -> Result<String, CodegenError> {
    emit_llvm_ir_impl(module, None, None)
}

/// Like `emit_llvm_ir` but overrides the target triple (and deduces data layout).
/// `target` may be a preset name (e.g. `"macos-arm64"`) or a raw LLVM triple.
pub fn emit_llvm_ir_with_target(
    module: &IrModule,
    target: Option<&str>,
) -> Result<String, CodegenError> {
    emit_llvm_ir_impl(module, None, target)
}

/// LLVM IR for a shared library: every function under its namespaced symbol
/// (`iris.name`, which a host declares with an asm label), and no `main`.
pub fn emit_llvm_ir_for_library(module: &IrModule) -> Result<String, CodegenError> {
    Ok(namespace_user_symbols(
        module,
        &emit_llvm_ir_impl(module, None, None)?,
    ))
}

/// Emit LLVM IR for an out-of-process sandboxed live worker: preserves all user
/// gateway symbols and `__iris_state_*` globals un-mangled, renames any source
/// `main`, and defines `main` to initialize program state and enter `@iris_worker_loop`.
pub(crate) fn emit_llvm_ir_for_live_worker(module: &IrModule) -> Result<String, CodegenError> {
    let mut base = emit_llvm_ir_impl(module, None, None)?;
    preserve_source_main_for_wrapper(module, "", &mut base);
    let (state_ctor_call, state_dtor_call) = state_calls(module);
    base.push_str(&format!(
        "\ndeclare i32 @iris_worker_loop()\n\n\
         define i32 @main(i32 %argc, ptr %argv) {{\nentry:\n  call void @iris_set_argv(i32 %argc, ptr %argv)\n{state_ctor_call}  %rc = call i32 @iris_worker_loop()\n{state_dtor_call}  ret i32 %rc\n}}\n"
    ));
    Ok(embed_security_policy_in_ir(
        base,
        &crate::security::get_security_policy(),
    ))
}

/// The LLVM name of a `main` that `MAIN_STATUS` calls.
pub(crate) const STARTED_MAIN: &str = "__iris_started_main";

/// Like `emit_llvm_ir` but for native binary: renames the entry to `iris_main`
/// and appends a C-compatible `main(i32, ptr)` wrapper.
pub fn emit_llvm_ir_for_binary(module: &IrModule) -> Result<String, CodegenError> {
    emit_llvm_ir_for_binary_with_target(module, None)
}

pub(crate) fn embed_security_policy_in_ir(
    mut ir: String,
    policy: &crate::security::SecurityPolicy,
) -> String {
    if policy.is_default_permissive() {
        return ir;
    }
    let spec = policy.to_runtime_spec().replace('\0', "");
    let byte_len = spec.len() + 1;
    let escaped = llvm_escape_string(&spec);
    ir.push_str(&format!(
        "\n@__iris_sandbox_spec = private unnamed_addr constant [{byte_len} x i8] c\"{escaped}\\00\", align 1\n"
    ));
    let marker = "  call void @iris_set_argv(i32 %argc, ptr %argv)\n";
    let init_call = "  call void @iris_sandbox_set_policy_spec(ptr @__iris_sandbox_spec, i32 1)\n";
    ir.replacen(marker, &format!("{marker}{init_call}"), 1)
}

/// Like `emit_llvm_ir_for_binary` but overrides the target triple.
pub fn emit_llvm_ir_for_binary_with_target(
    module: &IrModule,
    target: Option<&str>,
) -> Result<String, CodegenError> {
    emit_llvm_ir_for_binary_with_security(module, target, &crate::security::get_security_policy())
}

/// Like `emit_llvm_ir_for_binary_with_target`, validating and baking an explicit `SecurityPolicy`.
pub fn emit_llvm_ir_for_binary_with_security(
    module: &IrModule,
    target: Option<&str>,
    policy: &crate::security::SecurityPolicy,
) -> Result<String, CodegenError> {
    if let Err(err) = crate::security::validate_module_ffi_with_policy(&module.extern_fns, policy) {
        return Err(CodegenError::Unsupported {
            backend: "security".into(),
            detail: format!("E0407: {err}"),
        });
    }
    let ir = namespace_user_symbols(module, &emit_llvm_ir_impl(module, Some(()), target)?);
    Ok(embed_security_policy_in_ir(ir, policy))
}

thread_local! {
    /// Set only while emitting a debug build: the instruction loop then writes
    /// a source-location marker before each located IR instruction, which
    /// `debug_info::attach_debug_info` turns into `!dbg` metadata.
    static EMIT_DEBUG_LOCATIONS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set while a program is written whose `main` is added afterwards.
    static WHOLE_PROGRAM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Results of the function being emitted that have a slot reserved in its
    /// entry block for a fixed array copied out of a container (`%ubx_v<id>`).
    /// See `unbox_ptr_to_result`.
    static RESERVED_ARRAY_SLOTS: std::cell::RefCell<HashSet<u32>> =
        std::cell::RefCell::new(HashSet::new());
    /// Results of the function being emitted that are fixed arrays read out of
    /// a record or a state variable and used only while their owner cannot
    /// change: these point into the owner instead of copying it. See
    /// `find_array_views`.
    static ARRAY_VIEWS: std::cell::RefCell<HashSet<ValueId>> =
        std::cell::RefCell::new(HashSet::new());
    /// The program starts threads, so another one may change a number of its
    /// state: every read of it is a read of memory. `while !stop {}` read
    /// `stop` once and never ended.
    static STATE_IS_SHARED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A fixed array of scalars: held in stack storage, passed as a pointer to it.
pub(super) fn scalar_array_parts(ty: &IrType) -> Option<(&IrType, usize)> {
    match ty {
        IrType::Array { elem, len } if is_scalar_type(elem) => Some((elem, *len)),
        _ => None,
    }
}

/// The calls that start and end program state, for an entry wrapper: `var`
/// at the top level is set before the program runs and released after it, so
/// a state variable holding a record or a list does not outlive the program
/// (known-issues #215).
///
/// Threads that still run when `main` ends get a moment to finish first.
fn state_calls(module: &IrModule) -> (&'static str, &'static str) {
    let has_state = !module.state_vars().is_empty()
        && module
            .function_by_name(crate::ir::module::STATE_INIT_FN)
            .is_some();
    let starts_threads =
        |i: &IrInstr| matches!(i, IrInstr::Spawn { .. } | IrInstr::TaskGroupSpawn { .. });
    let mut instrs = (module.functions().iter())
        .flat_map(|f| f.blocks())
        .flat_map(|b| &b.instrs);
    match (has_state, instrs.any(starts_threads)) {
        (true, true) => (
            "  call void @__iris_state_ctor()\n",
            "  call void @iris_end_program(ptr @__iris_state_dtor)\n",
        ),
        (true, false) => (
            "  call void @__iris_state_ctor()\n",
            "  call void @__iris_state_dtor()\n",
        ),
        (false, true) => ("", "  call void @iris_end_program(ptr null)\n"),
        (false, false) => ("", ""),
    }
}

/// The type a record field or a state variable is stored as. A fixed array of
/// scalars is stored in place: its owner outlives the frame the array was made
/// in, and must not see later changes to it (known-issues #212). Everything
/// else is stored as it is passed.
fn llvm_storage_type(ty: &IrType) -> Result<String, CodegenError> {
    match scalar_array_parts(ty) {
        Some((elem, len)) => Ok(format!("[{len} x {}]", llvm_type_complete(elem)?)),
        None => llvm_type_complete(ty),
    }
}

/// Bytes taken by a fixed array of `len` elements of the scalar type `elem`.
fn scalar_array_bytes(elem: &IrType, len: usize) -> Result<usize, CodegenError> {
    let size = match llvm_type_complete(elem)?.as_str() {
        "i1" | "i8" => 1,
        "i16" | "half" | "bfloat" => 2,
        "i32" | "float" => 4,
        _ => 8,
    };
    Ok(size * len)
}

/// Copy a fixed array of scalars from `src` to `dst`.
pub(super) fn emit_array_copy(
    out: &mut String,
    dst: &str,
    src: &str,
    elem: &IrType,
    len: usize,
) -> Result<(), CodegenError> {
    let bytes = scalar_array_bytes(elem, len)?;
    writeln!(
        out,
        "  call void @llvm.memcpy.p0.p0.i64(ptr {dst}, ptr {src}, i64 {bytes}, i1 false)"
    )?;
    Ok(())
}

/// Name `%v<result>` the storage reserved in the entry block for this fixed
/// array of scalars. An alloca here would be taken again on every pass of a
/// loop (#174); it is kept only as a fallback.
fn emit_array_slot(
    out: &mut String,
    result: u32,
    elem: &IrType,
    len: usize,
) -> Result<(), CodegenError> {
    let ety = llvm_type_complete(elem)?;
    if RESERVED_ARRAY_SLOTS.with(|s| s.borrow().contains(&result)) {
        writeln!(
            out,
            "  %v{result} = getelementptr inbounds [{len} x {ety}], ptr %ubx_v{result}, i64 0, i64 0"
        )?;
    } else {
        writeln!(out, "  %v{result} = alloca [{len} x {ety}], align 16")?;
    }
    Ok(())
}

/// `%v<result>` = a fixed array of scalars of its own, copied from `src`.
fn emit_array_result(
    out: &mut String,
    result: u32,
    src: &str,
    elem: &IrType,
    len: usize,
) -> Result<(), CodegenError> {
    emit_array_slot(out, result, elem, len)?;
    emit_array_copy(out, &format!("%v{result}"), src, elem, len)
}

/// A function gives back a fixed array of scalars in a block its caller frees:
/// the array itself is in the callee's frame, which is gone by then. The
/// attributes tell LLVM what the runtime's allocator is, so it drops the pair
/// once the callee is inlined.
fn emit_returned_array(
    out: &mut String,
    src: &str,
    elem: &IrType,
    len: usize,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    *counter += 1;
    let block = format!("%arr_ret{counter}");
    let bytes = scalar_array_bytes(elem, len)?.max(1);
    writeln!(
        out,
        "  {block} = call noalias ptr @iris_alloc_bytes(i64 {bytes}) allockind(\"alloc,uninitialized\") allocsize(0) \"alloc-family\"=\"iris_array\""
    )?;
    emit_array_copy(out, &block, src, elem, len)?;
    Ok(block)
}

/// `%v<result>` = the fixed array a call gave back in `block`.
fn emit_received_array(
    out: &mut String,
    result: u32,
    block: &str,
    elem: &IrType,
    len: usize,
) -> Result<(), CodegenError> {
    emit_array_result(out, result, block, elem, len)?;
    emit_free_returned_array(out, block)
}

fn emit_free_returned_array(out: &mut String, block: &str) -> Result<(), CodegenError> {
    writeln!(
        out,
        "  call void @iris_free_bytes(ptr allocptr {block}) allockind(\"free\") \"alloc-family\"=\"iris_array\""
    )?;
    Ok(())
}

/// The fixed arrays read out of a record or a state variable that need no copy
/// of their own: every use is in the block of the read, and nothing up to the
/// last use can change or free the owner. `c.a[i]` in a loop would otherwise
/// copy the whole array for each element. A state variable's element is also
/// written this way: `S[i] = v` stores into the variable itself, which makes
/// the `state_set` that follows a copy onto itself.
fn find_array_views(func: &IrFunction) -> HashSet<ValueId> {
    let mut uses: HashMap<ValueId, Vec<(BlockId, usize)>> = HashMap::new();
    let mut candidates: Vec<(ValueId, BlockId, usize)> = Vec::new();
    for block in func.blocks() {
        for (i, instr) in block.instrs.iter().enumerate() {
            for op in instr.operands() {
                uses.entry(op).or_default().push((block.id, i));
            }
            let read = match instr {
                IrInstr::GetField { result, .. } => Some(*result),
                IrInstr::BuiltinCall { result, name, .. } if name == "state_get" => Some(*result),
                _ => None,
            };
            if let Some(r) = read {
                if func.value_type(r).and_then(scalar_array_parts).is_some() {
                    candidates.push((r, block.id, i));
                }
            }
        }
    }
    let quiet = |instr: &IrInstr| {
        matches!(
            instr,
            IrInstr::ArrayLoad { .. }
                | IrInstr::BinOp { .. }
                | IrInstr::UnaryOp { .. }
                | IrInstr::Cast { .. }
                | IrInstr::ConstInt { .. }
                | IrInstr::ConstFloat { .. }
                | IrInstr::ConstBool { .. }
                | IrInstr::ConstStr { .. }
                | IrInstr::GetField { .. }
                | IrInstr::CellLoad { .. }
                | IrInstr::Retain { .. }
        )
    };
    let mut views = HashSet::new();
    for (array, block, at) in candidates {
        let Some(used) = uses.get(&array) else {
            continue;
        };
        if used.iter().any(|(b, _)| *b != block) {
            continue;
        }
        let last = used.iter().map(|(_, i)| *i).max().unwrap_or(at);
        let Some(instrs) = func
            .blocks()
            .iter()
            .find(|b| b.id == block)
            .map(|b| &b.instrs)
        else {
            continue;
        };
        let of_state = matches!(instrs[at], IrInstr::BuiltinCall { .. });
        let fits = instrs[at + 1..=last].iter().enumerate().all(|(k, instr)| {
            let is_last = at + 1 + k == last;
            match instr {
                IrInstr::ArrayStore {
                    array: a, value, ..
                } => of_state && *a == array && *value != array,
                // Its own element, written back; a second write would need
                // the first one done, which it is.
                IrInstr::BuiltinCall { name, args, .. } if name == "state_set" => {
                    of_state
                        && is_last
                        && args.get(1) == Some(&array)
                        && args.first().and_then(|n| const_str_literal(func, *n))
                            == state_name_of(func, &instrs[at])
                }
                // Copied straight into the new record.
                IrInstr::MakeStruct { .. } => is_last && !of_state,
                IrInstr::ArrayLoad { index, .. } => *index != array,
                IrInstr::Retain { ptr } => *ptr != array,
                other => quiet(other) && !other.operands().contains(&array),
            }
        });
        if fits {
            views.insert(array);
        }
    }
    views
}

/// The strings that only name a state variable. The name is part of the
/// global's symbol, so no string is made for it: a board has no heap to make
/// one in.
fn state_names(func: &IrFunction) -> HashSet<ValueId> {
    let mut names = HashSet::new();
    let mut other_uses = HashSet::new();
    for instr in func.blocks().iter().flat_map(|b| &b.instrs) {
        match instr {
            IrInstr::BuiltinCall { name, args, .. }
                if name == "state_get" || name == "state_set" =>
            {
                names.extend(args.first());
                other_uses.extend(args.iter().skip(1));
            }
            other => other_uses.extend(other.operands()),
        }
    }
    names.retain(|n| !other_uses.contains(n));
    names
}

/// The variable a `state_get` or `state_set` names.
fn state_name_of(func: &IrFunction, instr: &IrInstr) -> Option<String> {
    match instr {
        IrInstr::BuiltinCall { args, .. } => args.first().and_then(|n| const_str_literal(func, *n)),
        _ => None,
    }
}

/// `emit_llvm_ir_for_binary` plus DWARF debug information mapping the code
/// back to the files in `source_map` (see `compile_file_to_module_debug`).
/// `count_lines`: for `iris dap`, whose sessions can step backwards.
pub fn emit_llvm_ir_for_binary_debug(
    module: &IrModule,
    source_map: &crate::compiler::SourceMap,
    count_lines: bool,
) -> Result<String, CodegenError> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            EMIT_DEBUG_LOCATIONS.with(|flag| flag.set(false));
        }
    }
    EMIT_DEBUG_LOCATIONS.with(|flag| flag.set(true));
    let _reset = Reset;
    let policy = crate::security::get_security_policy();
    if let Err(err) = crate::security::validate_module_ffi_with_policy(&module.extern_fns, &policy)
    {
        return Err(CodegenError::Unsupported {
            backend: "security".into(),
            detail: format!("E0407: {err}"),
        });
    }
    let ir = embed_security_policy_in_ir(
        namespace_user_symbols(module, &emit_llvm_ir_impl(module, Some(()), None)?),
        &policy,
    );
    Ok(crate::codegen::debug_info::attach_debug_info(
        &ir,
        module,
        source_map,
        count_lines,
    ))
}

/// Like `emit_llvm_ir_for_binary` but for `EmitKind::Eval`: the `@main` wrapper
/// prints the return value of the entry function to stdout (instead of using it
/// as an exit code), then returns 0.  This makes the captured stdout identical
/// to what the interpreter would return.
pub fn emit_llvm_ir_for_eval(module: &IrModule) -> Result<String, CodegenError> {
    emit_llvm_ir_for_eval_with_target(module, None)
}

/// Like `emit_llvm_ir_for_eval` but overrides the target triple.
pub fn emit_llvm_ir_for_eval_with_target(
    module: &IrModule,
    target: Option<&str>,
) -> Result<String, CodegenError> {
    emit_llvm_ir_for_named_eval_with_target(module, None, target)
}

fn fresh_wrapper_symbol(module: &IrModule, stem: &str) -> String {
    if !module
        .functions()
        .iter()
        .any(|function| function.name == stem)
    {
        return stem.to_owned();
    }
    for suffix in 1usize.. {
        let candidate = format!("{stem}_{suffix}");
        if !module
            .functions()
            .iter()
            .any(|function| function.name == candidate)
        {
            return candidate;
        }
    }
    unreachable!("the finite IRIS module cannot exhaust wrapper symbol names")
}

fn rename_emitted_function(ir: &mut String, from: &str, to: &str) {
    *ir = ir.replace(&format!("@{from}("), &format!("@{to}("));
}

/// Prefix of user functions in a native executable. `.` cannot occur in an
/// IRIS or C identifier, so a prefixed name collides with neither.
pub(crate) const USER_SYMBOL_PREFIX: &str = "iris.";

/// In a native executable, user functions share one symbol namespace with
/// the C runtime and the platform libraries it links. A user function named
/// like one of their symbols (`send`, `log`, `exit`) then fails to link, or,
/// against a shared C library, silently replaces the library's definition
/// for the runtime as well. So every reference to a user function, whether a
/// definition, a call, or a function pointer, is renamed `@iris.<name>`.
/// Compiler-internal functions (`__` names) and the C entry point `main`
/// keep their names; quoted text (string constants) is left alone.
fn namespace_user_symbols(module: &IrModule, ir: &str) -> String {
    let names: HashSet<&str> = module
        .functions()
        .iter()
        .map(|function| function.name.as_str())
        .filter(|name| !name.starts_with("__") && *name != "main")
        .collect();
    if names.is_empty() {
        return ir.to_owned();
    }
    let is_ident =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'$' | b'-');
    let bytes = ir.as_bytes();
    let mut out = String::with_capacity(ir.len() + ir.len() / 16);
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            // LLVM escapes `"` inside quoted text, so the next one closes it.
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += 1;
                }
                at += 1;
            }
            b'@' => {
                let start = at + 1;
                let mut end = start;
                while end < bytes.len() && is_ident(bytes[end]) {
                    end += 1;
                }
                if names.contains(&ir[start..end]) {
                    out.push_str(&ir[copied..start]);
                    out.push_str(USER_SYMBOL_PREFIX);
                    copied = start;
                }
                at = end;
            }
            _ => at += 1,
        }
    }
    out.push_str(&ir[copied..]);
    out
}

/// A native eval/test wrapper owns the C ABI symbol `main`. When a different
/// source function is selected as the entry point, keep the user's IRIS `main`
/// callable under a private symbol instead of emitting two LLVM definitions of
/// `@main`.
/// Return `Some(preserved_name)` when `"main"` was renamed out of the way.
fn preserve_source_main_for_wrapper(
    module: &IrModule,
    selected: &str,
    ir: &mut String,
) -> Option<String> {
    if selected != "main"
        && module
            .functions()
            .iter()
            .any(|function| function.name == "main")
    {
        let preserved = fresh_wrapper_symbol(module, "__iris_source_main");
        rename_emitted_function(ir, "main", &preserved);
        Some(preserved)
    } else {
        None
    }
}

pub(crate) fn emit_llvm_ir_for_named_eval_with_target(
    module: &IrModule,
    entry_name: Option<&str>,
    target: Option<&str>,
) -> Result<String, CodegenError> {
    // Get the base LLVM IR (no binary wrapper — we'll add our own).
    WHOLE_PROGRAM.set(entry_name.is_none());
    let base = emit_llvm_ir_impl(module, None, target);
    WHOLE_PROGRAM.set(false);
    let mut base = base?;

    // Find the entry function, or the one that gives its result as text.
    let mut print_result = true;
    let entry = match entry_name {
        Some(name) => module
            .functions()
            .iter()
            .find(|f| f.name == name && f.params.is_empty()),
        None => crate::pass::derive_ops::shown_result(module).map(|shown| {
            use crate::pass::derive_ops::ShownResult;
            match shown {
                ShownResult::Value(func) => func,
                ShownResult::Nothing(func) => {
                    print_result = false;
                    func
                }
            }
        }),
    };

    let Some(entry_fn) = entry else {
        return if let Some(name) = entry_name {
            Err(CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!(
                    "cannot build native wrapper: zero-argument function '{}' not found",
                    name
                ),
            })
        } else {
            Ok(base)
        };
    };

    preserve_source_main_for_wrapper(module, &entry_fn.name, &mut base);
    let eval_entry = fresh_wrapper_symbol(module, "__iris_eval_entry");
    rename_emitted_function(&mut base, &entry_fn.name, &eval_entry);
    let mut base = namespace_user_symbols(module, &base);

    // Determine the LLVM return type of the entry function.
    let ret_llvm = llvm_type_complete(&entry_fn.return_ty).unwrap_or_else(|_| "i64".to_owned());

    // Build the call + print based on return type.
    let (call_line, print_line) = if ret_llvm == "void" {
        (format!("  call void @{eval_entry}()"), String::new())
    } else {
        let call = format!("  %eval_ret = call {ret_llvm} @{eval_entry}()");
        let print = match ret_llvm.as_str() {
            // Nothing is printed for a unit result, which can use the pointer
            // ABI, nor for a value that has no text form (a function, a
            // channel).
            _ if !print_result => String::new(),
            _ if matches!(&entry_fn.return_ty, IrType::Struct { name, fields } if name == "unit" && fields.is_empty()) => String::new(),
            "i64" if matches!(
                entry_fn.return_ty,
                IrType::Scalar(DType::U64 | DType::USize)
            ) =>
            {
                "  call void @iris_print_u64(i64 %eval_ret)".to_owned()
            }
            "i64" => "  call void @iris_print_i64(i64 %eval_ret)".to_owned(),
            "i32" => "  call void @iris_print_i32(i32 %eval_ret)".to_owned(),
            "double" => "  call void @iris_print_f64(double %eval_ret)".to_owned(),
            "float" => "  call void @iris_print_f32(float %eval_ret)".to_owned(),
            "i1" => "  %eval_bool = zext i1 %eval_ret to i32\n  call void @iris_print_bool(i32 %eval_bool)".to_owned(),
            _ => "  call void @iris_print_str(ptr %eval_ret)".to_owned(),
        };
        // The result is this wrapper's to release.
        let release = native_drop_kind(&entry_fn.return_ty)
            .filter(|_| ret_llvm == "ptr")
            .map(|kind| format!("\n  call void @iris_release_kind(ptr %eval_ret, i32 {kind})"));
        (call, print + release.as_deref().unwrap_or_default())
    };

    // Append the eval wrapper.
    let (state_ctor_call, state_dtor_call) = state_calls(module);
    // What the threads still say comes before the result, as interpreted.
    let threads_end = match state_dtor_call.contains("@iris_end_program") {
        true => "  call void @iris_end_program(ptr null)\n",
        false => "",
    };
    use std::fmt::Write as _;
    let _ = writeln!(
        base,
        "\ndefine i32 @main(i32 %argc, ptr %argv) {{\nentry:\n  call void @iris_set_argv(i32 %argc, ptr %argv)\n{state_ctor_call}{call_line}\n{threads_end}{print_line}\n{state_dtor_call}  ret i32 0\n}}\n",
    );

    Ok(embed_security_policy_in_ir(
        base,
        &crate::security::get_security_policy(),
    ))
}

/// A scalar field value inside a [`HarnessArg::Record`]. `F64Bits` carries
/// the exact IEEE-754 bit pattern so record inputs cross identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessRecordField {
    I64(i64),
    F64Bits(u64),
    Bool(bool),
}

/// One argument of a [`HarnessCall`]. `F64Bits` carries the exact IEEE-754
/// bit pattern, emitted as an LLVM hex float literal so no decimal rounding
/// can occur between the host and the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessArg {
    I64(i64),
    F64Bits(u64),
    Record(Vec<HarnessRecordField>),
}

/// A call made by the validation harness `main`. Each call prints exactly one
/// line: the `i64` result, or the bit pattern of an `f64` result as an `i64`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessCall {
    pub function: String,
    pub args: Vec<HarnessArg>,
}

/// Emit the module with a `main` that performs `calls` in order and prints
/// one decimal `i64` per call. Only scalar `i64`/`f64` signatures are
/// accepted, so the printed stream round-trips bit-exactly.
pub(crate) fn emit_llvm_ir_for_harness(
    module: &IrModule,
    calls: &[HarnessCall],
) -> Result<String, CodegenError> {
    use crate::ir::types::DType;
    use std::fmt::Write as _;

    let unsupported = |detail: String| CodegenError::Unsupported {
        backend: "llvm".into(),
        detail,
    };
    let mut base = emit_llvm_ir_impl(module, None, None)?;
    let preserved_main = preserve_source_main_for_wrapper(module, "", &mut base);

    let mut body = String::new();
    for (index, call) in calls.iter().enumerate() {
        let function = module.function_by_name(&call.function).ok_or_else(|| {
            unsupported(format!("harness target '{}' is undefined", call.function))
        })?;
        let llvm_callee = if call.function == "main" {
            preserved_main.as_deref().unwrap_or("main")
        } else {
            call.function.as_str()
        };
        if function.params.len() != call.args.len() {
            return Err(unsupported(format!(
                "harness call to '{}' passes {} arguments, function takes {}",
                call.function,
                call.args.len(),
                function.params.len()
            )));
        }
        let mut args = Vec::with_capacity(call.args.len());
        for (aidx, (param, arg)) in function.params.iter().zip(&call.args).enumerate() {
            match (&param.ty, arg) {
                (IrType::Scalar(DType::I64), HarnessArg::I64(value)) => {
                    args.push(format!("i64 {value}"))
                }
                (IrType::Scalar(DType::F64), HarnessArg::F64Bits(bits)) => {
                    args.push(format!("double 0x{bits:016X}"))
                }
                (IrType::Struct { name, fields }, HarnessArg::Record(field_vals))
                    if fields.len() == field_vals.len() =>
                {
                    let alloca = format!("%in_{index}_{aidx}");
                    let _ = writeln!(body, "  {alloca} = alloca %{name}");
                    for (fidx, ((_, fty), fval)) in fields.iter().zip(field_vals.iter()).enumerate()
                    {
                        let ptr = format!("%inptr_{index}_{aidx}_{fidx}");
                        let _ = writeln!(
                            body,
                            "  {ptr} = getelementptr inbounds %{name}, ptr {alloca}, i32 0, i32 {fidx}"
                        );
                        match (fty, fval) {
                            (IrType::Scalar(DType::I64), HarnessRecordField::I64(v)) => {
                                let _ = writeln!(body, "  store i64 {v}, ptr {ptr}");
                            }
                            (IrType::Scalar(DType::F64), HarnessRecordField::F64Bits(bits)) => {
                                let _ = writeln!(body, "  store double 0x{bits:016X}, ptr {ptr}");
                            }
                            (IrType::Scalar(DType::Bool), HarnessRecordField::Bool(b)) => {
                                let bit = u8::from(*b);
                                let _ = writeln!(body, "  store i1 {bit}, ptr {ptr}");
                            }
                            _ => {
                                return Err(unsupported(format!(
                                    "harness record field {fidx} for '{}' does not match {fty}",
                                    call.function
                                )))
                            }
                        }
                    }
                    args.push(format!("ptr {alloca}"));
                }
                (ty, _) => {
                    return Err(unsupported(format!(
                        "harness argument for '{}' does not match parameter type {ty}",
                        call.function
                    )))
                }
            }
        }
        let args = args.join(", ");
        match &function.return_ty {
            IrType::Scalar(DType::I64) => {
                let _ = writeln!(body, "  %r{index} = call i64 @{llvm_callee}({args})");
                let _ = writeln!(body, "  call void @iris_print_i64(i64 %r{index})");
            }
            IrType::Scalar(DType::F64) => {
                let _ = writeln!(body, "  %r{index} = call double @{llvm_callee}({args})");
                let _ = writeln!(body, "  %b{index} = bitcast double %r{index} to i64");
                let _ = writeln!(body, "  call void @iris_print_i64(i64 %b{index})");
            }
            IrType::Struct { name, fields } => {
                let _ = writeln!(body, "  %r{index} = call ptr @{llvm_callee}({args})");
                for (fidx, (_, fty)) in fields.iter().enumerate() {
                    let fptr = format!("%outp_{index}_{fidx}");
                    let fval = format!("%outv_{index}_{fidx}");
                    let _ = writeln!(
                        body,
                        "  {fptr} = getelementptr inbounds %{name}, ptr %r{index}, i32 0, i32 {fidx}"
                    );
                    match fty {
                        IrType::Scalar(DType::I64) => {
                            let _ = writeln!(body, "  {fval} = load i64, ptr {fptr}");
                            let _ = writeln!(body, "  call void @iris_print_i64(i64 {fval})");
                        }
                        IrType::Scalar(DType::F64) => {
                            let fbits = format!("%outb_{index}_{fidx}");
                            let _ = writeln!(body, "  {fval} = load double, ptr {fptr}");
                            let _ = writeln!(body, "  {fbits} = bitcast double {fval} to i64");
                            let _ = writeln!(body, "  call void @iris_print_i64(i64 {fbits})");
                        }
                        IrType::Scalar(DType::Bool) => {
                            let fbits = format!("%outb_{index}_{fidx}");
                            let _ = writeln!(body, "  {fval} = load i1, ptr {fptr}");
                            let _ = writeln!(body, "  {fbits} = zext i1 {fval} to i64");
                            let _ = writeln!(body, "  call void @iris_print_i64(i64 {fbits})");
                        }
                        other => {
                            return Err(unsupported(format!(
                                "harness record return field {fidx} of '{}' has unsupported type {other}",
                                call.function
                            )))
                        }
                    }
                }
            }
            other => {
                return Err(unsupported(format!(
                    "harness target '{}' returns {other}; only i64, f64, and flat records are supported",
                    call.function
                )))
            }
        }
    }
    let (state_ctor_call, state_dtor_call) = state_calls(module);
    let _ = writeln!(
        base,
        "\ndefine i32 @main(i32 %argc, ptr %argv) {{\nentry:\n  call void @iris_set_argv(i32 %argc, ptr %argv)\n{state_ctor_call}{body}{state_dtor_call}  ret i32 0\n}}\n"
    );
    Ok(base)
}

/// One binary per test file. The runner supplies a decimal index as the final
/// argument and starts a separate process for every test. Remove the index
/// before initialising the runtime so even global initialisers see normal args.
pub(crate) fn emit_llvm_ir_for_tests(
    module: &IrModule,
    names: &[String],
    target: Option<&str>,
) -> Result<String, CodegenError> {
    let mut ir = emit_llvm_ir_impl(module, None, target)?;
    preserve_source_main_for_wrapper(module, "", &mut ir);
    let (init, finish) = state_calls(module);

    // Decode locally to avoid introducing a dependency on a libc symbol
    // that the source program may itself declare with another signature.
    ir.push_str(
        r#"
define i32 @main(i32 %argc, ptr %argv) {
entry:
  %present = icmp sgt i32 %argc, 1
  br i1 %present, label %read, label %invalid
read:
  %count = sub i32 %argc, 1
  %slot = getelementptr ptr, ptr %argv, i32 %count
  %arg = load ptr, ptr %slot
  store ptr null, ptr %slot
  br label %parse
parse:
  %p = phi ptr [ %arg, %read ], [ %next, %digit ]
  %index = phi i32 [ 0, %read ], [ %sum, %digit ]
  %ch = load i8, ptr %p
  %end = icmp eq i8 %ch, 0
  br i1 %end, label %dispatch, label %digit
digit:
  %value = sub i8 %ch, 48
  %valid = icmp ult i8 %value, 10
  %n = zext i8 %value to i32
  %scaled = mul i32 %index, 10
  %sum = add i32 %scaled, %n
  %next = getelementptr i8, ptr %p, i32 1
  br i1 %valid, label %parse, label %invalid
invalid:
  ret i32 2
dispatch:
  call void @iris_set_argv(i32 %count, ptr %argv)
"#,
    );
    writeln!(ir, "{init}  switch i32 %index, label %invalid [")?;
    for i in 0..names.len() {
        writeln!(ir, "    i32 {i}, label %test{i}")?;
    }
    writeln!(ir, "  ]")?;
    for (i, name) in names.iter().enumerate() {
        let status = crate::pass::derive_ops::status_name(name);
        let f = module
            .function_by_name(&status)
            .or_else(|| module.function_by_name(name))
            .filter(|f| f.params.is_empty())
            .ok_or_else(|| CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!(
                    "cannot build native test wrapper: zero-argument function '{name}' not found"
                ),
            })?;
        let ty = llvm_type_complete(&f.return_ty)?;
        writeln!(ir, "test{i}:")?;
        if ty == "void" {
            writeln!(ir, "  call void @{}()\n{finish}  ret i32 0", f.name)?;
            continue;
        }
        writeln!(ir, "  %ret{i} = call {ty} @{}()", f.name)?;
        ir.push_str(finish);
        match ty.as_str() {
            "i1" => {
                writeln!(ir, "  br i1 %ret{i}, label %pass, label %fail{i}\nfail{i}:")?;
                writeln!(ir, "  call void @iris_print_bool(i32 0)")?;
            }
            "i32" | "i64" => {
                writeln!(ir, "  %ok{i} = icmp eq {ty} %ret{i}, 0")?;
                writeln!(ir, "  br i1 %ok{i}, label %pass, label %fail{i}\nfail{i}:")?;
                writeln!(ir, "  call void @iris_print_{ty}({ty} %ret{i})")?;
            }
            _ => {
                writeln!(ir, "  ret i32 2")?;
                continue;
            }
        }
        writeln!(ir, "  ret i32 1")?;
    }
    ir.push_str("pass:\n  ret i32 0\n}\n");
    Ok(embed_security_policy_in_ir(
        namespace_user_symbols(module, &ir),
        &crate::security::get_security_policy(),
    ))
}

/// A field or variant may carry a trait name before its methods have been
/// resolved. Table construction and dispatch must agree on the slot order,
/// including the final destructor slot.
fn vtable_methods<'a>(module: &'a IrModule, name: &str, ty: &'a IrType) -> &'a [TraitMethodSig] {
    match ty {
        IrType::TraitObject { methods, .. } if !methods.is_empty() => methods,
        _ => module
            .trait_def(name)
            .map(Vec::as_slice)
            .unwrap_or_default(),
    }
}

fn emit_llvm_ir_impl(
    module: &IrModule,
    for_binary: Option<()>,
    target_override: Option<&str>,
) -> Result<String, CodegenError> {
    if let Err(err) = crate::security::validate_module_ffi(&module.extern_fns) {
        return Err(CodegenError::Unsupported {
            backend: "security".into(),
            detail: format!("E0407: {err}"),
        });
    }
    let mut out = String::new();
    super::field_writes::start_module();

    // Resolve target triple and data layout.
    let triple: &str = match target_override {
        Some(t) => target_preset_to_triple(t).unwrap_or(t),
        None => native_target_triple(),
    };
    let layout = target_data_layout(triple);
    // What a debugger shows, and what other code calls, has to be an ordinary value.
    let on_its_own = WHOLE_PROGRAM.get() || for_binary.is_some();
    let common = ["x86_64", "aarch64", "arm64"]
        .iter()
        .any(|a| triple.starts_with(a))
        && !triple.contains("-none");
    super::packed_choices::start_module(
        module,
        on_its_own && common && !EMIT_DEBUG_LOCATIONS.get(),
    );

    // ── Header ────────────────────────────────────────────────────────────
    writeln!(out, "; IRIS Complete LLVM IR — phase 49")?;
    writeln!(
        out,
        "; Struct/array types lowered, typed calls, alloca for fixed arrays.\n"
    )?;
    writeln!(out, "target datalayout = \"{}\"", layout)?;
    writeln!(out, "target triple = \"{}\"\n", triple)?;

    // ── Named struct type declarations ────────────────────────────────────
    // Collect struct names in stable order for deterministic output.
    let mut struct_names: Vec<&str> = module.struct_defs.keys().map(|s| s.as_str()).collect();
    struct_names.sort();
    for name in &struct_names {
        let fields = &module.struct_defs[*name];
        let field_tys: Result<Vec<String>, CodegenError> =
            fields.iter().map(|(_, ft)| llvm_storage_type(ft)).collect();
        writeln!(out, "%{} = type {{ {} }}", name, field_tys?.join(", "))?;
    }
    if !struct_names.is_empty() {
        writeln!(out)?;
    }

    // Compiler-generated destructors for native records. The runtime calls
    // these when a NATIVE_OBJECT refcount reaches zero. They release only the
    // fields that the GC annotation pass retains on the record's behalf; the
    // runtime frees the record block itself afterwards.
    for name in &struct_names {
        let fields = &module.struct_defs[*name];
        let drop_name = native_drop_fn_name(name);
        writeln!(out, "define internal void @{drop_name}(ptr %p) {{")?;
        writeln!(out, "entry:")?;
        for (i, (_, fty)) in fields.iter().enumerate() {
            let Some(kind) = native_drop_kind(fty) else {
                continue;
            };
            if llvm_type_complete(fty)? != "ptr" {
                continue;
            }
            writeln!(
                out,
                "  %df{i} = getelementptr inbounds %{name}, ptr %p, i32 0, i32 {i}"
            )?;
            writeln!(out, "  %dv{i} = load ptr, ptr %df{i}, align 8")?;
            writeln!(
                out,
                "  call void @iris_release_kind(ptr %dv{i}, i32 {kind})"
            )?;
        }
        writeln!(out, "  ret void")?;
        writeln!(out, "}}\n")?;
    }

    // Continuation struct for effect handler resume support.
    writeln!(out, "%Continuation = type {{ i32, i64 }}")?;
    writeln!(out)?;
    emit_handler_adapters(module, &mut out)?;

    // ── Program state (`var` at the top level) ───────────────────────────
    // One global per variable, named so a host can find it for state
    // handoff, and a constructor that runs the initializer before `main`.
    // (A JIT host calls the initializer itself; on a bare-metal target,
    // whose startup code runs no constructors, the embedded entry does.)
    let starts_threads = |i: &IrInstr| {
        matches!(
            i,
            IrInstr::Spawn { .. } | IrInstr::TaskGroupSpawn { .. } | IrInstr::ParFor { .. }
        )
    };
    let mut instrs = (module.functions().iter())
        .flat_map(|f| f.blocks())
        .flat_map(|b| &b.instrs);
    STATE_IS_SHARED.set(instrs.any(starts_threads));
    for (name, ty) in module.state_vars() {
        writeln!(
            out,
            "@{}{} = global {} zeroinitializer",
            STATE_GLOBAL_PREFIX,
            name,
            llvm_storage_type(ty)?
        )?;
    }
    let bare_metal = triple.starts_with("avr") || triple.contains("-none");
    let is_wasm = triple.starts_with("wasm");
    let is_64bit = !triple.starts_with("wasm32")
        && !triple.starts_with("avr")
        && !triple.starts_with("i386")
        && !triple.starts_with("i686")
        && !triple.starts_with("arm-")
        && !triple.starts_with("armv")
        && !triple.starts_with("thumb");
    let has_state_ctor = !module.state_vars().is_empty()
        && !bare_metal
        && module
            .function_by_name(crate::ir::module::STATE_INIT_FN)
            .is_some();
    if has_state_ctor {
        writeln!(out, "@__iris_state_initialized = internal global i1 false")?;
        writeln!(
            out,
            "@llvm.global_ctors = appending global [1 x {{ i32, ptr, ptr }}] [{{ i32, ptr, ptr }} {{ i32 65535, ptr @__iris_state_ctor, ptr null }}]"
        )?;
        writeln!(
            out,
            "define internal void @__iris_state_ctor() {{\nentry:\n  %already = load i1, ptr @__iris_state_initialized\n  br i1 %already, label %done, label %init\ninit:\n  store i1 true, ptr @__iris_state_initialized\n  %ready = call i64 @{}()\n  br label %done\ndone:\n  ret void\n}}",
            crate::ir::module::STATE_INIT_FN
        )?;
        writeln!(out, "define internal void @__iris_state_dtor() {{")?;
        writeln!(out, "entry:")?;
        for (name, ty) in module.state_vars() {
            let Some(kind) = runtime_rc_kind_for_type(ty) else {
                continue;
            };
            let global = format!("@{STATE_GLOBAL_PREFIX}{name}");
            writeln!(out, "  %held_{name} = load ptr, ptr {global}")?;
            writeln!(
                out,
                "  call void @iris_release_kind(ptr %held_{name}, i32 {kind})"
            )?;
            writeln!(out, "  store ptr null, ptr {global}")?;
        }
        writeln!(out, "  ret void")?;
        writeln!(out, "}}")?;
        writeln!(out)?;
    }

    // ── Collect global string constants ───────────────────────────────────
    let mut str_table: HashMap<String, usize> = HashMap::new();
    let mut str_vec: Vec<String> = Vec::new();
    for func in module.functions() {
        for block in func.blocks() {
            for instr in &block.instrs {
                match instr {
                    IrInstr::ConstStr { value, .. } | IrInstr::TapeRecord { op: value, .. } => {
                        if !str_table.contains_key(value) {
                            let idx = str_vec.len();
                            str_table.insert(value.clone(), idx);
                            str_vec.push(value.clone());
                        }
                    }
                    IrInstr::TensorOp { op, .. } => match op {
                        TensorOp::Einsum { notation } => {
                            if !str_table.contains_key(notation) {
                                let idx = str_vec.len();
                                str_table.insert(notation.clone(), idx);
                                str_vec.push(notation.clone());
                            }
                        }
                        TensorOp::Reduce { op: red_op, .. } => {
                            if !str_table.contains_key(red_op) {
                                let idx = str_vec.len();
                                str_table.insert(red_op.clone(), idx);
                                str_vec.push(red_op.clone());
                            }
                        }
                        _ => {}
                    },
                    // An extern call is dispatched through the effect machinery
                    // using its own name as the effect name, so that name needs a
                    // string constant. Without this the lookup at the dispatch
                    // site fell back to index 0 and passed whatever string
                    // happened to be first in the table — producing runtime
                    // failures naming absurd effects like ',' or '=='.
                    IrInstr::CallExtern { name, .. } => {
                        if !str_table.contains_key(name) {
                            let idx = str_vec.len();
                            str_table.insert(name.clone(), idx);
                            str_vec.push(name.clone());
                        }
                    }
                    IrInstr::PushHandler { arms } => {
                        for arm in arms {
                            if !str_table.contains_key(&arm.effect_name) {
                                let idx = str_vec.len();
                                str_table.insert(arm.effect_name.clone(), idx);
                                str_vec.push(arm.effect_name.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for ext in &module.extern_fns {
        if !str_table.contains_key(&ext.name) {
            let idx = str_vec.len();
            str_table.insert(ext.name.clone(), idx);
            str_vec.push(ext.name.clone());
        }
    }
    for (idx, content) in str_vec.iter().enumerate() {
        let escaped = llvm_escape_string(content);
        let len = content.len() + 1;
        writeln!(
            out,
            "@.str.{} = private unnamed_addr constant [{} x i8] c\"{}\\00\", align 1",
            idx, len, escaped
        )?;
        // One cache slot per literal: the first `ConstStr` execution interns a
        // process-wide immortal copy (see iris_intern_lit in iris_runtime.c).
        // Emitting the literal itself as the value handed static memory to the
        // RC release path, which could free it through a record field.
        writeln!(out, "@.str.cache.{} = private global ptr null", idx)?;
    }
    if !str_vec.is_empty() {
        writeln!(out)?;
    }

    // ── Trait-object vtables ──────────────────────────────────────────────
    //
    // `MakeTraitObject` records both the trait and the *concrete* type at the
    // coercion site, so the set of methods a given trait object can dispatch to
    // is known statically. That makes a constant vtable per (trait, concrete)
    // pair sufficient: no runtime construction, and the slot layout is the
    // trait's own declaration order, which `IrType::TraitObject` already stores.
    //
    // Slots with no matching impl are emitted as `ptr null`. That can only be
    // reached by calling a method the concrete type does not implement, which
    // the front end rejects; emitting null keeps the table shape uniform rather
    // than silently shifting every later slot.
    let mut vtables: Vec<(String, String, Vec<String>)> = Vec::new();
    {
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for func in module.functions() {
            for block in func.blocks() {
                for instr in &block.instrs {
                    if let IrInstr::MakeTraitObject {
                        target_trait,
                        concrete_ty,
                        result_ty,
                        ..
                    } = instr
                    {
                        if !seen.insert((target_trait.clone(), concrete_ty.clone())) {
                            continue;
                        }
                        let methods = vtable_methods(module, target_trait, result_ty);
                        let impls = module.trait_impl_methods();
                        let entries = impls.get(target_trait);
                        let mut slots = Vec::with_capacity(methods.len() + 1);
                        for method in methods {
                            let mangled = entries.and_then(|es| {
                                es.iter()
                                    .find(|(c, m, _)| c == concrete_ty && m == &method.name)
                                    .map(|(_, _, mangled)| mangled.clone())
                            });
                            slots.push(match mangled {
                                Some(f) => format!("ptr @{}", f),
                                None => "ptr null".to_owned(),
                            });
                        }
                        // The last slot drops the value, if it needs that.
                        let drop_fn = format!("{DYN_DROP_FN}{target_trait}__{concrete_ty}");
                        slots.push(match module.function_by_name(&drop_fn) {
                            Some(_) => format!("ptr @{drop_fn}"),
                            None => "ptr @iris_drop_nothing".to_owned(),
                        });
                        vtables.push((target_trait.clone(), concrete_ty.clone(), slots));
                    }
                }
            }
        }
        vtables.sort();
    }
    for (tname, cname, slots) in &vtables {
        writeln!(
            out,
            "@vt_{}_{} = private unnamed_addr constant [{} x ptr] [{}], align 8",
            tname,
            cname,
            slots.len(),
            slots.join(", ")
        )?;
    }
    if !vtables.is_empty() {
        writeln!(
            out,
            "define internal i64 @iris_drop_nothing(ptr %0) {{\n  ret i64 0\n}}\n"
        )?;
    }

    // ── Runtime declarations ──────────────────────────────────────────────
    emit_runtime_declares(&mut out, for_binary.is_some() && !is_wasm)?;
    super::packed_choices::write_helpers(&mut out)?;
    // LLVM's AArch64 backend rejects coldcc during instruction selection.
    // Keep the cold attribute everywhere, using the special ABI only on x64.
    emit_checked_helpers(
        &mut out,
        is_64bit,
        triple.starts_with("x86_64-") && !bare_metal,
        module.source.is_some(),
        &IntKind::used_by(module),
    )?;
    if let Some(src) = &module.source {
        // The file names a runtime error position indexes (`iris_loc >> 44`).
        for (i, file) in src.files.iter().enumerate() {
            writeln!(
                out,
                "@.iris_src_f{i} = private unnamed_addr constant [{} x i8] c\"{}\\00\"",
                file.name.len() + 1,
                llvm_escape_string(&file.name)
            )?;
        }
        let entries: Vec<String> = (0..src.files.len())
            .map(|i| format!("ptr @.iris_src_f{i}"))
            .collect();
        writeln!(
            out,
            "@.iris_src_files = private unnamed_addr constant [{} x ptr] [{}]\n",
            src.files.len(),
            entries.join(", ")
        )?;
    }

    // ── Extern (FFI) function declarations & weak fallbacks ──────────────
    for ext in &module.extern_fns {
        let ret_s = llvm_extern_ret_type(&ext.ret_ty)?;
        let param_defs: Vec<String> = ext
            .param_types
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let ty = llvm_type_complete(t).unwrap_or_else(|_| "ptr".to_owned());
                format!("{} %a{}", ty, i)
            })
            .collect();
        // On bare metal the board support package supplies every extern;
        // a fallback would only drag in the hosted runtime's abort.
        if bare_metal {
            let param_types: Vec<String> = ext
                .param_types
                .iter()
                .map(|t| llvm_type_complete(t).unwrap_or_else(|_| "ptr".to_owned()))
                .collect();
            writeln!(
                out,
                "declare {} @{}({})\n",
                ret_s,
                ext.name,
                param_types.join(", ")
            )?;
            continue;
        }
        // A plain C function (`extern def fabs`) is declared, so the linker
        // finds it in the C library -- or names it as missing. The weak stub
        // is only for an effect operation some handler intercepts, which may
        // have no implementation at all. A weak definition in the program's
        // own object stops the linker looking in libraries, so the stub does:
        // it calls the C library's function, or stops the program.
        if !has_effect_handler(module, &ext.name) {
            let param_types: Vec<String> = ext
                .param_types
                .iter()
                .map(|t| llvm_type_complete(t).unwrap_or_else(|_| "ptr".to_owned()))
                .collect();
            writeln!(
                out,
                "declare {} @{}({})\n",
                ret_s,
                ext.name,
                param_types.join(", ")
            )?;
            continue;
        }
        let name_idx = str_table.get(&ext.name).copied().unwrap_or(0);
        writeln!(
            out,
            "define weak {} @{}({}) {{",
            ret_s,
            ext.name,
            param_defs.join(", ")
        )?;
        writeln!(
            out,
            "  %found = call ptr @iris_extern_or_abort(ptr @.str.{name_idx})"
        )?;
        let call = format!("call {ret_s} %found({})", param_defs.join(", "));
        if ret_s == "void" {
            writeln!(out, "  {call}\n  ret void\n}}\n")?;
        } else {
            writeln!(out, "  %result = {call}\n  ret {ret_s} %result\n}}\n")?;
        }
    }

    // ── Build function signature map for typed calls ──────────────────────
    // Maps function name → (return_type_string, Vec<param_type_string>)
    let mut fn_sigs: HashMap<String, (String, Vec<String>)> = HashMap::new();
    for func in module.functions() {
        let ret_s = llvm_type_complete(&func.return_ty).unwrap_or_else(|_| "ptr".to_owned());
        let is_lambda = func.name.starts_with("__lambda_");
        let param_ss: Vec<String> = if is_lambda {
            // All lambdas use uniform calling convention: (ptr %env, user_params...)
            let mut ss = vec!["ptr".to_owned()]; // env
            for p in func.params.iter().skip(func.capture_count) {
                ss.push(llvm_type_complete(&p.ty).unwrap_or_else(|_| "ptr".to_owned()));
            }
            ss
        } else {
            func.params
                .iter()
                .map(|p| llvm_type_complete(&p.ty).unwrap_or_else(|_| "ptr".to_owned()))
                .collect()
        };
        fn_sigs.insert(func.name.clone(), (ret_s, param_ss));
    }

    let entry_llvm_name: Option<String> = for_binary.and_then(|_| {
        module
            .function_by_name(crate::pass::derive_ops::MAIN_STATUS)
            .or_else(|| module.functions().iter().find(|f| f.name == "main"))
            .map(|f| f.name.clone())
            .or_else(|| {
                module
                    .functions()
                    .iter()
                    .find(|f| f.params.is_empty())
                    .map(|f| f.name.clone())
            })
    });

    // `main` itself where another function starts the program: C has a `main`, too.
    let main_has_starter = entry_llvm_name.as_deref() == Some(crate::pass::derive_ops::MAIN_STATUS);

    // Pre-compute call-graph recursion so `@__iris_chk_call_loc` only guards
    // functions that can participate in unbounded recursion cycles.
    let recursive_fns: HashSet<String> = {
        let mut edges: HashMap<&str, Vec<&str>> = HashMap::new();
        for f in module.functions() {
            let mut callees: Vec<&str> = Vec::new();
            for b in f.blocks() {
                for instr in &b.instrs {
                    if let IrInstr::Call { callee, .. } = instr {
                        callees.push(callee.as_str());
                    }
                }
            }
            edges.insert(f.name.as_str(), callees);
        }
        let mut rec = HashSet::new();
        for f in module.functions() {
            let start = f.name.as_str();
            let mut visited: HashSet<&str> = HashSet::new();
            let mut stack: Vec<&str> = edges.get(start).cloned().unwrap_or_default();
            while let Some(cur) = stack.pop() {
                if cur == start {
                    rec.insert(start.to_owned());
                    break;
                }
                if visited.insert(cur) {
                    if let Some(nexts) = edges.get(cur) {
                        stack.extend(nexts.iter().copied());
                    }
                }
            }
        }
        rec
    };

    let nonneg_params = if for_binary.is_some() {
        analyze_nonneg_params(module, entry_llvm_name.as_deref())
    } else {
        HashMap::new()
    };
    // Specialized workers replace the source-level parameter layout. A
    // debugger needs the original list/record pointers at each breakpoint.
    let raw_list_specs =
        if for_binary.is_some() && is_64bit && !EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get) {
            analyze_raw_list_specializable(module, entry_llvm_name.as_deref())
        } else {
            HashMap::new()
        };

    let mut range_md: std::collections::BTreeMap<i64, u32> = std::collections::BTreeMap::new();

    // ── Function definitions ──────────────────────────────────────────────
    for func in module.functions() {
        let llvm_name = if entry_llvm_name.as_deref() == Some(func.name.as_str()) {
            "iris_main"
        } else if main_has_starter && func.name == "main" {
            STARTED_MAIN
        } else {
            &func.name
        };
        let entry_rename = match main_has_starter {
            true => Some(("main", STARTED_MAIN)),
            false => entry_llvm_name.as_deref().map(|orig| (orig, "iris_main")),
        };
        let entry_nn = nonneg_params
            .get(&func.name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if let Some(spec) = raw_list_specs.get(&func.name) {
            let ctx = RawListWorkerCtx {
                list_vid: spec.param_val_id,
                elem_kind: spec.elem_kind,
                all_specs: &raw_list_specs,
            };
            emit_raw_list_worker_ir(
                func,
                spec,
                entry_rename,
                entry_nn,
                &ctx,
                &str_table,
                &fn_sigs,
                &recursive_fns,
                &mut range_md,
                module,
                &mut out,
            )?;
        }
        let start = out.len();
        emit_function_ir_with_name(
            func,
            llvm_name,
            for_binary.is_some(),
            entry_rename,
            entry_nn,
            raw_list_specs.get(&func.name),
            &str_table,
            &fn_sigs,
            &recursive_fns,
            &mut range_md,
            module,
            &mut out,
        )?;
        super::packed_choices::unroll_recursion(func, llvm_name, start, &mut out);
    }

    // ── Spawn trampolines ─────────────────────────────────────────────────
    // For each __spawn_N function with parameters (captures), generate a
    // trampoline wrapper that takes a single `ptr` (array of boxed captures),
    // unpacks them, and calls the real spawn body function.
    super::field_writes::emit_needed_functions(module, &mut out)?;
    emit_par_map_adapters(module, &mut out)?;

    for func in module.functions() {
        if !(func.name.starts_with("__spawn_") || func.name.starts_with("__async_spawn_")) {
            continue;
        }
        let tramp_name = format!("{}_trampoline", func.name);
        writeln!(out, "define ptr @{}(ptr %arg) {{", tramp_name)?;
        writeln!(out, "entry:")?;
        for (i, p) in func.params.iter().enumerate() {
            let slot = format!("%slot{}", i);
            writeln!(out, "  {} = getelementptr ptr, ptr %arg, i64 {}", slot, i)?;
            let raw = format!("%raw{}", i);
            writeln!(out, "  {} = load ptr, ptr {}", raw, slot)?;
            // Unbox to the expected parameter type.
            let param_llvm_ty = llvm_type_complete(&p.ty).unwrap_or_else(|_| "ptr".to_owned());
            if param_llvm_ty == "i64" {
                writeln!(out, "  %p{} = call i64 @iris_unbox_i64(ptr {})", i, raw)?;
            } else if param_llvm_ty == "i32" {
                writeln!(out, "  %p{} = call i64 @iris_unbox_i64(ptr {})", i, raw)?;
                writeln!(out, "  %p{}t = trunc i64 %p{} to i32", i, i)?;
            } else if param_llvm_ty == "double" {
                writeln!(out, "  %p{} = call double @iris_unbox_f64(ptr {})", i, raw)?;
            } else if param_llvm_ty == "i1" {
                writeln!(out, "  %p{}i = call i32 @iris_unbox_bool(ptr {})", i, raw)?;
                writeln!(out, "  %p{} = trunc i32 %p{}i to i1", i, i)?;
            } else if let Some(unbox_fn) = runtime_unbox_helper_for_type(&p.ty) {
                writeln!(out, "  %p{} = call ptr @{}(ptr {})", i, unbox_fn, raw)?;
            } else {
                // ptr types (closures, structs, etc.) — already unboxed ptr.
                writeln!(out, "  %p{} = bitcast ptr {} to ptr", i, raw)?;
            }
        }
        // Group cancellation is observed at task entry. Captures are unpacked
        // first so both paths can share one cleanup block and release every
        // boxed argument exactly once.
        writeln!(
            out,
            "  %task_cancelled = call i32 @iris_current_task_cancelled()"
        )?;
        writeln!(out, "  %task_cancelled_i1 = icmp ne i32 %task_cancelled, 0")?;
        writeln!(
            out,
            "  br i1 %task_cancelled_i1, label %task_cleanup, label %task_run"
        )?;
        writeln!(out, "task_run:")?;
        // Build call args.
        let call_args: Vec<String> = func
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let ty_s = llvm_type_complete(&p.ty).unwrap_or_else(|_| "ptr".to_owned());
                if ty_s == "i32" {
                    format!("i32 %p{}t", i)
                } else {
                    format!("{} %p{}", ty_s, i)
                }
            })
            .collect();
        let spawn_ret_ty = fn_sigs
            .get(&func.name)
            .map(|(ret_s, _)| ret_s.as_str())
            .unwrap_or("i64");
        if spawn_ret_ty == "void" {
            writeln!(out, "  call void @{}({})", func.name, call_args.join(", "))?;
        } else {
            writeln!(
                out,
                "  %spawn_ret = call {} @{}({})",
                spawn_ret_ty,
                func.name,
                call_args.join(", ")
            )?;
            if scalar_array_parts(&func.return_ty).is_some() {
                emit_free_returned_array(&mut out, "%spawn_ret")?;
            } else if spawn_ret_ty == "ptr" {
                if let Some(ret_kind) = runtime_rc_kind_for_type(&func.return_ty) {
                    writeln!(
                        out,
                        "  call void @iris_release_kind(ptr %spawn_ret, i32 {})",
                        ret_kind
                    )?;
                }
            }
        }
        writeln!(out, "  br label %task_cleanup")?;
        writeln!(out, "task_cleanup:")?;
        for i in 0..func.params.len() {
            writeln!(out, "  call void @iris_drop_box(ptr %raw{})", i)?;
        }
        writeln!(out, "  call void @iris_free_bytes(ptr %arg)")?;
        writeln!(out, "  ret ptr null")?;
        writeln!(out, "}}\n")?;
    }

    if entry_llvm_name.is_some() {
        writeln!(out, "define i32 @main(i32 %argc, ptr %argv) {{")?;
        writeln!(out, "  call void @iris_set_argv(i32 %argc, ptr %argv)")?;
        if has_state_ctor {
            writeln!(out, "  call void @__iris_state_ctor()")?;
        }
        writeln!(out, "  %r = call i64 @iris_main()")?;
        if has_state_ctor {
            writeln!(out, "  call void @__iris_state_dtor()")?;
        }
        writeln!(out, "  %r32 = trunc i64 %r to i32")?;
        writeln!(out, "  ret i32 %r32")?;
        writeln!(out, "}}\n")?;
    }
    if !range_md.is_empty() {
        for (bound, md_id) in &range_md {
            writeln!(out, "!{md_id} = !{{i64 0, i64 {bound}}}")?;
        }
        writeln!(out)?;
    }
    // Whole-binary transaction elision: `iris_tx_global_depth` is only ever
    // incremented by `iris_transaction_begin`. In a closed binary that never
    // calls it, every `tx_depth == 0` guard is provably true, so bind the name
    // to an internal constant 0 and let LLVM fold the guards away.
    if for_binary.is_some() && !out.contains("call i64 @iris_transaction_begin(") {
        out = out.replacen(
            "@iris_tx_global_depth = external dso_local global i64",
            "@iris_tx_global_depth = internal unnamed_addr constant i64 0, align 8",
            1,
        );
    }
    // Post-process emitted IR to correct occasional FP-width mismatches
    // where an instruction like `fptosi float %vN to i64` was emitted but
    // the `%vN` value is actually defined as `double` earlier in the IR.
    // This can happen when value-type bookkeeping and emitted instructions
    // get out of sync for constants/folded expressions. Fixing here avoids
    // clang rejecting the IR.
    {
        let mut lines: Vec<String> = out.lines().map(|s| s.to_owned()).collect();
        // Build a map of value -> its first-definition line (to check its type).
        let mut val_type: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for ln in &lines {
            if let Some(idx) = ln.find(" = ") {
                let lhs = ln[..idx].trim();
                if lhs.starts_with('%') {
                    // lhs like "%v3"
                    // Try to extract a type from the rhs, e.g. "fmul double ..." or "fadd float ..."
                    let rhs = ln[idx + 3..].trim();
                    if rhs.starts_with("fmul ")
                        || rhs.starts_with("fadd ")
                        || rhs.starts_with("fsub ")
                    {
                        if rhs.contains(" double ") {
                            val_type.insert(lhs.to_string(), "double".to_string());
                        } else if rhs.contains(" float ") {
                            val_type.insert(lhs.to_string(), "float".to_string());
                        }
                    } else if rhs.starts_with("fptrunc ") {
                        val_type.insert(lhs.to_string(), "float".to_string());
                    } else if rhs.starts_with("fpext ") {
                        val_type.insert(lhs.to_string(), "double".to_string());
                    }
                }
            }
        }
        // Now fix fptosi float %vN occurrences when val_type says %vN is double.
        for ln in &mut lines {
            if ln.contains("fptosi float %") {
                // find the %vN
                if let Some(p) = ln.find("fptosi float %") {
                    let rest = &ln[p + "fptosi float ".len()..];
                    if let Some(end) = rest.find(' ') {
                        let vname = &rest[..end];
                        let key = vname.to_string();
                        if let Some(t) = val_type.get(&key) {
                            if t == "double" {
                                *ln = ln.replacen("fptosi float ", "fptosi double ", 1);
                            }
                        }
                    }
                }
            }
        }
        out = lines.join("\n");
        out.push('\n');
    }

    // GPU first: a `par for` on the GPU is not also vectorised.
    if crate::codegen::cuda::offloading() && for_binary.is_some() {
        out = crate::codegen::cuda::offload(module, &out)?;
    }
    if crate::codegen::simd::enabled() {
        out = crate::codegen::simd::simdize(module, &out)?;
    }
    crate::codegen::pgo::apply_settings(module, out)
}

// ---------------------------------------------------------------------------
// Function emission
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn emit_function_ir(
    func: &IrFunction,
    str_table: &HashMap<String, usize>,
    fn_sigs: &HashMap<String, (String, Vec<String>)>,
    module: &IrModule,
    out: &mut String,
) -> Result<(), CodegenError> {
    let empty_rec = HashSet::new();
    let mut range_md = std::collections::BTreeMap::new();
    emit_function_ir_with_name(
        func,
        &func.name,
        false,
        None,
        &[],
        None,
        str_table,
        fn_sigs,
        &empty_rec,
        &mut range_md,
        module,
        out,
    )
}

#[allow(clippy::too_many_arguments)]
fn emit_raw_list_worker_ir(
    func: &IrFunction,
    spec: &RawListSpec,
    entry_rename: Option<(&str, &str)>,
    entry_param_nonneg: &[bool],
    raw_list_ctx: &RawListWorkerCtx<'_>,
    str_table: &HashMap<String, usize>,
    fn_sigs: &HashMap<String, (String, Vec<String>)>,
    recursive_fns: &HashSet<String>,
    range_md: &mut std::collections::BTreeMap<i64, u32>,
    module: &IrModule,
    out: &mut String,
) -> Result<(), CodegenError> {
    let ret = llvm_type_complete(&func.return_ty)?;
    let mut parts: Vec<String> = Vec::with_capacity(func.params.len() + 1);
    for (i, p) in func.params.iter().enumerate() {
        if i == spec.param_idx {
            if spec.other_ptr_params {
                parts.push("ptr %__raw_data".to_owned());
            } else {
                parts.push("ptr noalias %__raw_data".to_owned());
            }
            parts.push("i64 %__raw_len".to_owned());
        } else {
            parts.push(format!(
                "{} {}",
                llvm_type_complete(&p.ty)?,
                param_ref(&p.name)
            ));
        }
    }
    let is_pure = func
        .blocks()
        .iter()
        .all(|b| b.instrs.iter().all(|i| !is_side_effecting(i)));
    let mut attrs = if is_pure { " nounwind" } else { "" }.to_owned();
    let total_instrs: usize = func.blocks().iter().map(|b| b.instrs.len()).sum();
    if !recursive_fns.contains(&func.name) {
        if total_instrs <= 80 {
            attrs.push_str(" alwaysinline");
        } else {
            attrs.push_str(" inlinehint");
        }
    } else {
        attrs.push_str(" align 32");
    }
    writeln!(
        out,
        "define internal dso_local {} @{}({}){} {{",
        ret,
        raw_list_worker_name(&func.name),
        parts.join(", "),
        attrs
    )?;
    emit_function_body(
        func,
        llvm_name_unused(&func.name),
        entry_rename,
        entry_param_nonneg,
        Some(raw_list_ctx),
        None,
        None,
        str_table,
        fn_sigs,
        recursive_fns,
        range_md,
        module,
        out,
    )?;
    writeln!(out, "}}\n")?;
    Ok(())
}

fn llvm_name_unused(s: &str) -> &str {
    s
}

/// Emit one function with an optional LLVM name override (e.g. "iris_main") and
/// optional entry rename so that calls to the entry are emitted with the override name.
#[allow(clippy::too_many_arguments)]
fn emit_function_ir_with_name(
    func: &IrFunction,
    llvm_name: &str,
    is_binary: bool,
    entry_rename: Option<(&str, &str)>,
    entry_param_nonneg: &[bool],
    wrapper_spec: Option<&RawListSpec>,
    str_table: &HashMap<String, usize>,
    fn_sigs: &HashMap<String, (String, Vec<String>)>,
    recursive_fns: &HashSet<String>,
    range_md: &mut std::collections::BTreeMap<i64, u32>,
    module: &IrModule,
    out: &mut String,
) -> Result<(), CodegenError> {
    let tre_fast_worker =
        emit_monotone_add_tre_fast_worker(func, llvm_name, entry_rename, module, out)?;
    let ret = llvm_type_complete(&func.return_ty)?;

    let cc = func.capture_count;
    let is_lambda = func.name.starts_with("__lambda_");
    let is_par_body = func.name.starts_with("__par_body_");

    // All lambdas use uniform calling convention: (ptr %env, user_params...).
    let params_str = if is_lambda {
        let mut parts = vec!["ptr %env".to_owned()];
        for p in func.params.iter().skip(cc) {
            parts.push(format!(
                "{} {}",
                llvm_type_complete(&p.ty)?,
                param_ref(&p.name)
            ));
        }
        parts.join(", ")
    } else if is_par_body {
        // `iris_par_for` invokes the body as `fn(int64_t i, void* env)`, so the
        // signature is fixed at two parameters no matter how many values the
        // body captured. The lowerer emits them as params 1.. — those are
        // unpacked from `%env` in the entry block instead. See issue 12.
        let loop_var = func
            .params
            .first()
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "__par_i".to_owned());
        format!("i64 {}, ptr %env", param_ref(&loop_var))
    } else {
        let params: Result<Vec<String>, CodegenError> = func
            .params
            .iter()
            .map(|p| {
                Ok(format!(
                    "{} {}",
                    llvm_type_complete(&p.ty)?,
                    param_ref(&p.name)
                ))
            })
            .collect();
        params?.join(", ")
    };

    // Determine function attributes.
    let is_pure = func
        .blocks()
        .iter()
        .all(|b| b.instrs.iter().all(|i| !is_side_effecting(i)));
    // `nounwind` only. `willreturn` promises the function finishes, which a
    // loop or recursion without side effects need not do: with the promise,
    // LLVM turned an endless recursion into a breakpoint trap, and may delete
    // an endless loop outright.
    let mut attrs = if is_pure { " nounwind" } else { "" }.to_owned();
    if recursive_fns.contains(&func.name) {
        attrs.push_str(" align 32");
    }

    let is_exported = func
        .attrs
        .iter()
        .any(|a| matches!(a.name.as_str(), "export" | "extern" | "c_export"));
    let linkage = if is_binary && !is_exported {
        if llvm_name == "iris_main" || llvm_name == "main" {
            "dso_local "
        } else {
            "internal dso_local "
        }
    } else {
        ""
    };

    writeln!(
        out,
        "define {}{} @{}({}){} {{",
        linkage, ret, llvm_name, params_str, attrs
    )?;

    // For lambdas with captures: emit capture extraction preamble.
    // (Preamble is emitted inside the entry block by emit_function_body.)

    emit_function_body(
        func,
        llvm_name,
        entry_rename,
        entry_param_nonneg,
        None,
        wrapper_spec,
        tre_fast_worker.as_ref().map(|(n, max)| (n.as_str(), *max)),
        str_table,
        fn_sigs,
        recursive_fns,
        range_md,
        module,
        out,
    )?;
    writeln!(out, "}}\n")?;
    Ok(())
}

fn par_map_adapter_name(func: &IrFunction, result: ValueId) -> String {
    let owner: String = func
        .name
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    format!("__iris_par_map_adapter_{}_{}", owner, result.0)
}

fn emit_par_map_adapters(module: &IrModule, out: &mut String) -> Result<(), CodegenError> {
    for func in module.functions() {
        for block in func.blocks() {
            for instr in &block.instrs {
                let IrInstr::BuiltinCall {
                    result,
                    name,
                    args,
                    result_ty,
                } = instr
                else {
                    continue;
                };
                if name != "par_map" || args.len() != 2 {
                    continue;
                }

                let input_ty = match func.value_type(args[0]) {
                    Some(IrType::List(elem)) => (**elem).clone(),
                    other => {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: format!(
                            "internal compiler error: `par_map` over a `{}`, not a list (in {})",
                            other.map_or("?".to_string(), |t| t.to_string()),
                            func.name
                        ),
                        })
                    }
                };
                let output_ty = match (func.value_type(args[1]), result_ty) {
                    (Some(IrType::Fn { ret, .. }), _) => (**ret).clone(),
                    (_, IrType::List(elem)) => (**elem).clone(),
                    _ => {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: format!(
                                "internal compiler error: `par_map`'s result is not a list (in {})",
                                func.name
                            ),
                        })
                    }
                };
                let closure_target =
                    func.blocks()
                        .iter()
                        .flat_map(|b| &b.instrs)
                        .find_map(|candidate| match candidate {
                            IrInstr::MakeClosure {
                                result, fn_name, ..
                            } if *result == args[1] => Some(fn_name.as_str()),
                            _ => None,
                        });
                let needs_env = closure_target
                    .map(|target| target.starts_with("__lambda_"))
                    .unwrap_or(true);
                emit_par_map_adapter(
                    &par_map_adapter_name(func, *result),
                    &input_ty,
                    &output_ty,
                    needs_env,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

fn emit_par_map_adapter(
    name: &str,
    input_ty: &IrType,
    output_ty: &IrType,
    needs_env: bool,
    out: &mut String,
) -> Result<(), CodegenError> {
    writeln!(out, "define ptr @{}(ptr %closure, ptr %boxed_arg) {{", name)?;
    writeln!(out, "entry:")?;
    writeln!(out, "  %mapper = call ptr @iris_closure_fn(ptr %closure)")?;

    let input_llvm = llvm_type_complete(input_ty).unwrap_or_else(|_| "ptr".to_owned());
    let input_value = match input_ty {
        IrType::Scalar(DType::I64 | DType::U64 | DType::USize) => {
            writeln!(out, "  %arg = call i64 @iris_unbox_i64(ptr %boxed_arg)")?;
            "%arg".to_owned()
        }
        IrType::Scalar(DType::I32 | DType::U32) => {
            writeln!(
                out,
                "  %arg_wide = call i64 @iris_unbox_i64(ptr %boxed_arg)"
            )?;
            writeln!(out, "  %arg = trunc i64 %arg_wide to i32")?;
            "%arg".to_owned()
        }
        IrType::Scalar(DType::I8 | DType::U8) => {
            writeln!(
                out,
                "  %arg_wide = call i64 @iris_unbox_i64(ptr %boxed_arg)"
            )?;
            writeln!(out, "  %arg = trunc i64 %arg_wide to i8")?;
            "%arg".to_owned()
        }
        IrType::Scalar(DType::F64) => {
            writeln!(out, "  %arg = call double @iris_unbox_f64(ptr %boxed_arg)")?;
            "%arg".to_owned()
        }
        IrType::Scalar(DType::F32) => {
            writeln!(
                out,
                "  %arg_wide = call double @iris_unbox_f64(ptr %boxed_arg)"
            )?;
            writeln!(out, "  %arg = fptrunc double %arg_wide to float")?;
            "%arg".to_owned()
        }
        IrType::Scalar(DType::Bool) => {
            writeln!(
                out,
                "  %arg_wide = call i32 @iris_unbox_bool(ptr %boxed_arg)"
            )?;
            writeln!(out, "  %arg = trunc i32 %arg_wide to i1")?;
            "%arg".to_owned()
        }
        IrType::Str => {
            writeln!(out, "  %arg = call ptr @iris_unbox_str(ptr %boxed_arg)")?;
            "%arg".to_owned()
        }
        IrType::Struct { .. } => {
            writeln!(
                out,
                "  %arg = call ptr @iris_unbox_native_object(ptr %boxed_arg)"
            )?;
            "%arg".to_owned()
        }
        ty if runtime_unbox_helper_for_type(ty).is_some() => {
            writeln!(
                out,
                "  %arg = call ptr @{}(ptr %boxed_arg)",
                runtime_unbox_helper_for_type(ty).unwrap()
            )?;
            "%arg".to_owned()
        }
        _ => "%boxed_arg".to_owned(),
    };

    let output_llvm = llvm_type_complete(output_ty).unwrap_or_else(|_| "ptr".to_owned());
    let mut call_args = Vec::with_capacity(2);
    if needs_env {
        call_args.push("ptr %closure".to_owned());
    }
    call_args.push(format!("{} {}", input_llvm, input_value));
    writeln!(
        out,
        "  %mapped = call {} %mapper({})",
        output_llvm,
        call_args.join(", ")
    )?;

    match output_ty {
        IrType::Scalar(DType::I64) => {
            writeln!(out, "  %boxed = call ptr @iris_box_i64(i64 %mapped)")?;
        }
        IrType::Scalar(DType::U64 | DType::USize) => {
            writeln!(out, "  %boxed = call ptr @iris_box_u64(i64 %mapped)")?;
        }
        IrType::Scalar(DType::I32) => {
            writeln!(out, "  %boxed = call ptr @iris_box_i32(i32 %mapped)")?;
        }
        IrType::Scalar(DType::U32) => {
            writeln!(out, "  %mapped_wide = zext i32 %mapped to i64")?;
            writeln!(out, "  %boxed = call ptr @iris_box_i64(i64 %mapped_wide)")?;
        }
        IrType::Scalar(DType::I8) => {
            writeln!(out, "  %mapped_wide = sext i8 %mapped to i64")?;
            writeln!(out, "  %boxed = call ptr @iris_box_i64(i64 %mapped_wide)")?;
        }
        IrType::Scalar(DType::U8) => {
            writeln!(out, "  %mapped_wide = zext i8 %mapped to i64")?;
            writeln!(out, "  %boxed = call ptr @iris_box_i64(i64 %mapped_wide)")?;
        }
        IrType::Scalar(DType::F64) => {
            writeln!(out, "  %boxed = call ptr @iris_box_f64(double %mapped)")?;
        }
        IrType::Scalar(DType::F32) => {
            writeln!(out, "  %boxed = call ptr @iris_box_f32(float %mapped)")?;
        }
        IrType::Scalar(DType::Bool) => {
            writeln!(out, "  %mapped32 = zext i1 %mapped to i32")?;
            writeln!(out, "  %boxed = call ptr @iris_box_bool(i32 %mapped32)")?;
        }
        IrType::Str => {
            writeln!(out, "  %boxed = call ptr @iris_box_str(ptr %mapped)")?;
        }
        IrType::Struct { .. } => {
            writeln!(
                out,
                "  %boxed = call ptr @iris_box_native_object(ptr %mapped)"
            )?;
        }
        ty if runtime_box_helper_for_type(ty).is_some() => {
            writeln!(
                out,
                "  %boxed = call ptr @{}(ptr %mapped)",
                runtime_box_helper_for_type(ty).unwrap()
            )?;
        }
        IrType::Array { elem, len } if is_scalar_type(elem) => {
            writeln!(
                out,
                "  %boxed = call ptr @iris_box_scalar_array(ptr %mapped, i64 {})",
                scalar_array_bytes(elem, *len)?
            )?;
            emit_free_returned_array(out, "%mapped")?;
        }
        _ => {
            writeln!(out, "  %boxed = bitcast ptr %mapped to ptr")?;
        }
    }
    writeln!(out, "  ret ptr %boxed")?;
    writeln!(out, "}}\n")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_function_body(
    func: &IrFunction,
    llvm_name: &str,
    entry_rename: Option<(&str, &str)>,
    entry_param_nonneg: &[bool],
    raw_list_ctx: Option<&RawListWorkerCtx<'_>>,
    wrapper_spec: Option<&RawListSpec>,
    tre_fast_worker: Option<(&str, i64)>,
    str_table: &HashMap<String, usize>,
    fn_sigs: &HashMap<String, (String, Vec<String>)>,
    recursive_fns: &HashSet<String>,
    range_md: &mut std::collections::BTreeMap<i64, u32>,
    module: &IrModule,
    out: &mut String,
) -> Result<(), CodegenError> {
    // Value ids are per function: start this one's reserved slots afresh.
    RESERVED_ARRAY_SLOTS.with(|s| s.borrow_mut().clear());
    ARRAY_VIEWS.with(|v| *v.borrow_mut() = find_array_views(func));
    let nonneg_vals = analyze_func_nonneg_values(func, entry_param_nonneg);
    // Sub-pass A: inline constants.
    let mut consts: HashMap<ValueId, String> = HashMap::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            match instr {
                IrInstr::ConstFloat { result, value, ty } => {
                    // The number an `f32` holds, in case it is widened.
                    let value = match ty {
                        IrType::Scalar(DType::F32) => f64::from(*value as f32),
                        _ => *value,
                    };
                    consts.insert(*result, fmt_float(value));
                }
                IrInstr::ConstInt { result, value, .. } => {
                    consts.insert(*result, value.to_string());
                }
                IrInstr::ConstBool { result, value } => {
                    consts.insert(*result, if *value { "true" } else { "false" }.to_owned());
                }
                _ => {}
            }
        }
    }

    if let Some(tre) = find_monotone_add_tre(func, &consts, entry_rename, module) {
        return emit_monotone_add_tre_body(func, &tre, llvm_name, tre_fast_worker, out);
    }

    // Pre-compute blocks that end in `unreachable` — they must not appear as
    // phi predecessors, and nothing may be emitted after the terminator.
    //
    // `ProcessExit` was missing here. `exit(1)` inside an `if` arm emitted
    // `call void @exit` + `unreachable`, and then the arm's own `br` to the
    // merge block, giving one LLVM block two terminators. Clang did not
    // diagnose it -- it crashed outright with a bare stack dump, at every
    // optimisation level including -O0. Same shape as the `Panic` case this
    // guard was written for. See known-issues #51.
    let panic_blocks: HashSet<BlockId> = func
        .blocks()
        .iter()
        .filter(|b| b.instrs.iter().any(ends_block_with_unreachable))
        .map(|b| b.id)
        .collect();

    // Sub-pass B: phi sources for block-param SSA → LLVM phi conversion.
    // Skip phi contributions from panic blocks (they branch nowhere reachable).
    let mut phi_src: HashMap<(BlockId, usize), Vec<(BlockId, ValueId)>> = HashMap::new();
    for block in func.blocks() {
        if panic_blocks.contains(&block.id) {
            continue; // this block ends with unreachable — skip all branch args
        }
        for instr in &block.instrs {
            match instr {
                IrInstr::Br { target, args } => {
                    for (i, v) in args.iter().enumerate() {
                        phi_src
                            .entry((*target, i))
                            .or_default()
                            .push((block.id, *v));
                    }
                }
                IrInstr::CondBr {
                    then_block,
                    then_args,
                    else_block,
                    else_args,
                    ..
                } => {
                    for (i, v) in then_args.iter().enumerate() {
                        phi_src
                            .entry((*then_block, i))
                            .or_default()
                            .push((block.id, *v));
                    }
                    for (i, v) in else_args.iter().enumerate() {
                        phi_src
                            .entry((*else_block, i))
                            .or_default()
                            .push((block.id, *v));
                    }
                }
                _ => {}
            }
        }
    }

    // Sub-pass C: scalar fixed arrays keep their native element layout when
    // passed through a record field, parameter, or block argument. Looking
    // only at AllocArray results mistakes those aliases for boxed arrays.
    let mut scalar_arrays: HashSet<ValueId> = HashSet::new();
    for block in func.blocks() {
        for param in &block.params {
            if matches!(&param.ty, IrType::Array { elem, .. } | IrType::Slice { elem, .. } if is_scalar_type(elem))
            {
                scalar_arrays.insert(param.id);
            }
        }
        for instr in &block.instrs {
            if let Some(result) = instr.result() {
                if matches!(inferred_value_type(func, result, None), Some(IrType::Array { elem, .. } | IrType::Slice { elem, .. }) if is_scalar_type(&elem))
                {
                    scalar_arrays.insert(result);
                }
            }
            if let IrInstr::AllocArray {
                result, elem_ty, ..
            } = instr
            {
                if is_scalar_type(elem_ty) {
                    scalar_arrays.insert(*result);
                }
            }
        }
    }

    // Precompute closure fn_name mapping (for distinguishing lambda from regular fn).
    // Traces through MakeClosure, GetField, and scope lookups to find the
    // original function name for any closure value.
    let mut closure_fn_map: HashMap<ValueId, String> = HashMap::new();
    // Pass 1: direct MakeClosure instructions.
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::MakeClosure {
                result, fn_name, ..
            } = instr
            {
                closure_fn_map.insert(*result, fn_name.clone());
            }
        }
    }
    // Pass 2: propagate through MakeStruct + GetField chains.
    // A GetField on a struct returns the field value; if the field was set
    // via MakeStruct, we can trace back to the original MakeClosure.
    let mut struct_fields: HashMap<ValueId, Vec<ValueId>> = HashMap::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::MakeStruct { result, fields, .. } = instr {
                struct_fields.insert(*result, fields.clone());
            }
        }
    }
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::GetField {
                result,
                base,
                field_index,
                ..
            } = instr
            {
                if let Some(fields) = struct_fields.get(base) {
                    if let Some(field_val) = fields.get(*field_index) {
                        if let Some(fn_name) = closure_fn_map.get(field_val) {
                            closure_fn_map.insert(*result, fn_name.clone());
                        }
                    }
                }
            }
        }
    }

    let entry_id = func.blocks()[0].id;
    let mut gep_counter: u32 = 0;
    let unboxed_map_gets = find_unboxed_map_gets(func);

    // Precompute CFG predecessors (excluding panic blocks) for codegen opts.
    let mut cfg_preds: HashMap<BlockId, Vec<BlockId>> = HashMap::new();
    for b in func.blocks() {
        if panic_blocks.contains(&b.id) {
            continue;
        }
        match b.instrs.last() {
            Some(IrInstr::Br { target, .. }) => {
                cfg_preds.entry(*target).or_default().push(b.id);
            }
            Some(IrInstr::CondBr {
                then_block,
                else_block,
                ..
            }) => {
                cfg_preds.entry(*then_block).or_default().push(b.id);
                if else_block != then_block {
                    cfg_preds.entry(*else_block).or_default().push(b.id);
                }
            }
            Some(IrInstr::SwitchVariant {
                arms,
                default_block,
                ..
            }) => {
                let mut seen: HashSet<BlockId> = HashSet::new();
                for (_, t) in arms {
                    if seen.insert(*t) {
                        cfg_preds.entry(*t).or_default().push(b.id);
                    }
                }
                if let Some(d) = default_block {
                    if seen.insert(*d) {
                        cfg_preds.entry(*d).or_default().push(b.id);
                    }
                }
            }
            _ => {}
        }
    }

    // Sub-pass D: Build a map of emitted LLVM types for every SSA value.
    // This lets the Call handler detect type mismatches and insert coercions.
    let mut emitted_types: HashMap<ValueId, String> = HashMap::new();
    // Function parameters.
    for p in &func.params {
        if let Ok(ty_s) = llvm_type_complete(&p.ty) {
            emitted_types.insert(
                ValueId(
                    func.params
                        .iter()
                        .position(|pp| pp.name == p.name)
                        .unwrap_or(0) as u32,
                ),
                ty_s,
            );
        }
    }
    // Block parameters (phi nodes).
    for block in func.blocks() {
        for param in &block.params {
            if let Ok(ty_s) = llvm_type_complete(&param.ty) {
                emitted_types.insert(param.id, ty_s);
            }
        }
    }
    // Instructions.
    for block in func.blocks() {
        for instr in &block.instrs {
            match instr {
                IrInstr::ConstStr { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::ConstInt { result, ty, .. } => {
                    let s = llvm_type_complete(ty).unwrap_or_else(|_| "i64".to_owned());
                    emitted_types.insert(*result, s);
                }
                IrInstr::ConstFloat { result, ty, .. } => {
                    let s = llvm_type_complete(ty).unwrap_or_else(|_| "double".to_owned());
                    emitted_types.insert(*result, s);
                }
                IrInstr::ConstBool { result, .. } => {
                    emitted_types.insert(*result, "i1".to_owned());
                }
                // Sparsify yields a sparse handle (a heap object); Densify is typed
                // i64 by the lowerer and returns an nnz count. Registering these
                // lets downstream type checks — notably the return-value cast —
                // see the real types instead of guessing.
                IrInstr::Sparsify { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::Densify { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::SparseNnz { result, .. } => {
                    emitted_types.insert(*result, "i64".to_owned());
                }
                IrInstr::Call {
                    result: Some(r),
                    callee,
                    result_ty,
                    ..
                } => {
                    if let Some((ret_s, _)) = fn_sigs.get(callee) {
                        emitted_types.insert(*r, ret_s.clone());
                    } else {
                        let ty_s = result_ty
                            .as_ref()
                            .and_then(|t| llvm_type_complete(t).ok())
                            .unwrap_or_else(|| "ptr".to_owned());
                        emitted_types.insert(*r, ty_s);
                    }
                }
                IrInstr::BinOp { result, op, ty, .. } => {
                    // A comparison gives an `i1`, whatever type it compares.
                    let s = match op.is_comparison() {
                        true => "i1".to_owned(),
                        false => llvm_type_complete(ty).unwrap_or_else(|_| "i64".to_owned()),
                    };
                    emitted_types.insert(*result, s);
                }
                IrInstr::IsSome { result, .. } | IrInstr::IsOk { result, .. } => {
                    emitted_types.insert(*result, "i1".to_owned());
                }
                IrInstr::MakeStruct { result, .. }
                | IrInstr::MakeTuple { result, .. }
                | IrInstr::MakeClosure { result, .. }
                | IrInstr::AllocArray { result, .. }
                | IrInstr::ArrayCopy { result, .. }
                | IrInstr::MakeSome { result, .. }
                | IrInstr::MakeNone { result, .. }
                | IrInstr::MakeOk { result, .. }
                | IrInstr::MakeErr { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::MakeVariant { result, fields, .. } => {
                    if fields.is_empty() {
                        emitted_types.insert(*result, "i64".to_owned());
                    } else {
                        emitted_types.insert(*result, "ptr".to_owned());
                    }
                }
                IrInstr::TapeRecord { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::OptionUnwrap {
                    result, result_ty, ..
                }
                | IrInstr::ResultUnwrap {
                    result, result_ty, ..
                }
                | IrInstr::ResultUnwrapErr {
                    result, result_ty, ..
                } => {
                    // As for `ListGet` below.
                    let s = match result_ty {
                        IrType::Scalar(_) => {
                            llvm_type_complete(result_ty).unwrap_or_else(|_| "ptr".to_owned())
                        }
                        _ => "ptr".to_owned(),
                    };
                    emitted_types.insert(*result, s);
                }
                // CallClosure: inline indirect call returns the native type.
                IrInstr::CallClosure {
                    result: Some(result),
                    result_ty,
                    ..
                } => {
                    let s = llvm_type_complete(result_ty).unwrap_or_else(|_| "ptr".to_owned());
                    emitted_types.insert(*result, s);
                }
                // ListGet/ListPop/MapGet/ChanRecv: runtime returns boxed IrisVal*,
                // we unbox to the element type, so emitted type matches the elem type.
                IrInstr::ListGet {
                    result,
                    list: _list,
                    elem_ty,
                    ..
                }
                | IrInstr::ListPop {
                    result,
                    list: _list,
                    elem_ty,
                    ..
                } => {
                    // Every scalar is unboxed to its own LLVM type
                    // (`unbox_ptr_to_result`): a `u8` element is an `i8`, a
                    // `u64` an `i64`. Recording `ptr` for those made the
                    // next comparison `icmp eq ptr` of an `i8` (#159).
                    let s = match elem_ty {
                        IrType::Scalar(_) => {
                            llvm_type_complete(elem_ty).unwrap_or_else(|_| "ptr".to_owned())
                        }
                        _ => "ptr".to_owned(),
                    };
                    emitted_types.insert(*result, s);
                }
                IrInstr::ChanRecv {
                    result, elem_ty, ..
                } => {
                    // As `ListGet`: a scalar is unboxed to its own type.
                    let s = match elem_ty {
                        IrType::Scalar(_) => {
                            llvm_type_complete(elem_ty).unwrap_or_else(|_| "ptr".to_owned())
                        }
                        _ => "ptr".to_owned(),
                    };
                    emitted_types.insert(*result, s);
                }
                IrInstr::MapGet { result, .. } => {
                    let ty_s = if unboxed_map_gets.contains(result) {
                        "i1".to_owned()
                    } else {
                        "ptr".to_owned()
                    };
                    emitted_types.insert(*result, ty_s);
                }
                IrInstr::GetField {
                    result, result_ty, ..
                }
                | IrInstr::GetElement {
                    result, result_ty, ..
                }
                | IrInstr::CellLoad {
                    result, result_ty, ..
                } => {
                    let s = llvm_type_complete(result_ty).unwrap_or_else(|_| "ptr".to_owned());
                    emitted_types.insert(*result, s);
                }
                IrInstr::CellNew { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                IrInstr::UnaryOp { result, ty, .. }
                | IrInstr::Cast {
                    result, to_ty: ty, ..
                } => {
                    let s = llvm_type_complete(ty).unwrap_or_else(|_| "i64".to_owned());
                    emitted_types.insert(*result, s);
                }
                // ValueToStr always returns a string pointer.
                IrInstr::ValueToStr { result, .. } => {
                    emitted_types.insert(*result, "ptr".to_owned());
                }
                // Instructions that always return i64.
                IrInstr::StrLen { result, .. }
                | IrInstr::ListLen { result, .. }
                | IrInstr::MapLen { result, .. } => {
                    emitted_types.insert(*result, "i64".to_owned());
                }
                // Retain/Release have no result.
                _ => {
                    // For other instructions that produce a result, fall back to
                    // func.value_type if available.
                    if let Some(r) = instr_result_id(instr) {
                        if let Some(ty) = func.value_type(r) {
                            if let Ok(s) = llvm_type_complete(ty) {
                                emitted_types.insert(r, s);
                            }
                        }
                    }
                }
            }
        }
    }

    async_reload_types(func, &mut emitted_types);

    // ── Alloca preamble (entry block) ─────────────────────────────────────
    // Emit all scalar array allocas at the top of the entry block.
    let mut alloca_emitted: HashSet<ValueId> = HashSet::new();
    for block in func.blocks() {
        for instr in &block.instrs {
            if let IrInstr::AllocArray {
                result,
                elem_ty,
                size,
                ..
            } = instr
            {
                if scalar_arrays.contains(result) && !alloca_emitted.contains(result) {
                    // Will be emitted inline at the alloca instruction site.
                    alloca_emitted.insert(*result);
                    let _ = (elem_ty, size); // used below in emit_instr_ir
                }
            }
        }
    }

    // Sub-pass E: Pre-compute phi arm coercions.
    // When a phi incoming value has an emitted LLVM type that differs from
    // the phi's declared type, we insert a coercion instruction in the
    // predecessor block (before its terminator) and use the coerced name
    // in the phi node.
    let mut phi_casts: HashMap<(BlockId, usize, BlockId), String> = HashMap::new();
    let mut phi_cast_instrs: HashMap<BlockId, Vec<String>> = HashMap::new();
    for block in func.blocks() {
        if block.id == entry_id {
            continue;
        }
        for (i, param) in block.params.iter().enumerate() {
            let expected_ty = llvm_type_complete(&param.ty)?;
            if let Some(srcs) = phi_src.get(&(block.id, i)) {
                for (pred_id, v) in srcs {
                    // Skip constants – they are untyped literals in LLVM IR.
                    if consts.contains_key(v) {
                        continue;
                    }
                    if let Some(actual_ty) = emitted_types.get(v) {
                        if *actual_ty != expected_ty {
                            gep_counter += 1;
                            let vstr = llvm_val(*v, &consts, func);
                            let cast_name = format!("%phi_cast{}", gep_counter);
                            let cast_instr = if actual_ty == "ptr" && expected_ty.starts_with('i') {
                                format!(
                                    "  {} = ptrtoint ptr {} to {}",
                                    cast_name, vstr, expected_ty
                                )
                            } else if expected_ty == "ptr" && actual_ty.starts_with('i') {
                                format!("  {} = inttoptr {} {} to ptr", cast_name, actual_ty, vstr)
                            } else if actual_ty.starts_with('i') && expected_ty.starts_with('i') {
                                let aw = bit_width(actual_ty);
                                let ew = bit_width(&expected_ty);
                                if aw > ew {
                                    format!(
                                        "  {} = trunc {} {} to {}",
                                        cast_name, actual_ty, vstr, expected_ty
                                    )
                                } else {
                                    format!(
                                        "  {} = zext {} {} to {}",
                                        cast_name, actual_ty, vstr, expected_ty
                                    )
                                }
                            } else if (actual_ty == "float" || actual_ty == "double")
                                && (expected_ty == "float" || expected_ty == "double")
                            {
                                // Float widening/narrowing — use proper LLVM FP casts.
                                if actual_ty == "float" && expected_ty == "double" {
                                    format!("  {} = fpext float {} to double", cast_name, vstr)
                                } else {
                                    format!("  {} = fptrunc double {} to float", cast_name, vstr)
                                }
                            } else {
                                format!(
                                    "  {} = bitcast {} {} to {}",
                                    cast_name, actual_ty, vstr, expected_ty
                                )
                            };
                            phi_casts.insert((block.id, i, *pred_id), cast_name);
                            phi_cast_instrs
                                .entry(*pred_id)
                                .or_default()
                                .push(cast_instr);
                        }
                    }
                }
            }
        }
    }

    // Compute reachable blocks from entry so we skip dead blocks left by
    // loop unrolling (unreachable blocks may reference undefined values).
    let reachable: HashSet<BlockId> = {
        let mut visited = HashSet::new();
        let mut stack = vec![entry_id];
        while let Some(bid) = stack.pop() {
            if !visited.insert(bid) {
                continue;
            }
            if let Some(b) = func.blocks().iter().find(|b| b.id == bid) {
                for instr in &b.instrs {
                    match instr {
                        IrInstr::Br { target, .. } => {
                            stack.push(*target);
                        }
                        IrInstr::CondBr {
                            then_block,
                            else_block,
                            ..
                        } => {
                            stack.push(*then_block);
                            stack.push(*else_block);
                        }
                        IrInstr::SwitchVariant {
                            arms,
                            default_block,
                            ..
                        } => {
                            for (_, bb) in arms {
                                stack.push(*bb);
                            }
                            if let Some(def_bb) = default_block {
                                stack.push(*def_bb);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        visited
    };

    let mut heap_cells: Vec<(ValueId, i32)> = Vec::new();
    for b in func.blocks().iter().filter(|b| reachable.contains(&b.id)) {
        for instr in &b.instrs {
            if let IrInstr::CellNew {
                result, elem_ty, ..
            } = instr
            {
                if let Some(kind) = runtime_rc_kind_for_type(elem_ty) {
                    if !heap_cells.iter().any(|(id, _)| id == result) {
                        heap_cells.push((*result, kind));
                    }
                }
            }
        }
    }
    let stack_concats = find_stack_concat_i64(func, &emitted_types, &panic_blocks);
    let state_names = state_names(func);
    let borrowed_reads = super::borrowed_reads::borrowed_reads(func);
    let iv_nsw_adds =
        non_overflow_iv_adds(func, &consts, &emitted_types, &cfg_preds, &panic_blocks);
    let diamonds = find_branchless_diamonds(
        func,
        &consts,
        &emitted_types,
        &cfg_preds,
        &phi_casts,
        &panic_blocks,
    );
    let mut versioned_loops = find_versioned_list_loops(
        func,
        &consts,
        &emitted_types,
        &cfg_preds,
        &phi_casts,
        &panic_blocks,
    );
    // Inside a raw-list worker the data/len are already SSA registers, so a
    // duplicated slow loop plus preheader guards only bloats the worker and
    // blocks inlining into its caller (quicksort's `partition`).
    if raw_list_ctx.is_some() {
        versioned_loops.retain(|_, p| p.aux_lag.is_none());
    }
    let bounded_scalar_arrays = find_bounded_scalar_arrays(func, &scalar_arrays, &consts);
    // A debugger shows every element when its line has run.
    let array_lanes = if EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get) {
        HashMap::new()
    } else {
        super::array_lanes::find(func, &scalar_arrays)
    };
    let counted_push_loops = find_counted_push_loops(
        func,
        &consts,
        &emitted_types,
        &cfg_preds,
        &phi_casts,
        &reachable,
        &panic_blocks,
        &versioned_loops,
        module,
    );

    // Loops that leave to the same block add their arms to the same phis, so
    // they are taken in the order of their blocks, not in that of a hash table.
    let mut versioned_in_order: Vec<_> = versioned_loops.values().collect();
    versioned_in_order.sort_unstable_by_key(|plan| plan.header_id);
    let mut counted_in_order: Vec<_> = counted_push_loops.values().collect();
    counted_in_order.sort_unstable_by_key(|plan| plan.header_id);
    let mut extra_phi_arms: HashMap<(BlockId, usize), Vec<(String, String)>> = HashMap::new();
    let mut pred_label_override: HashMap<(BlockId, BlockId), String> = HashMap::new();
    for plan in &versioned_in_order {
        pred_label_override.insert(
            (plan.header_id, plan.preheader_id),
            format!("fast_slow_{}", plan.header_id.0),
        );
    }
    for plan in counted_in_order {
        let hid = plan.header_id.0;
        pred_label_override.insert(
            (plan.header_id, plan.preheader_id),
            format!("cpush_slow_{hid}"),
        );
        let target_exit_id = plan
            .gc_edge_exit
            .as_ref()
            .map_or(plan.exit_id, |g| g.real_exit_id);
        let exit_vals = plan
            .gc_edge_exit
            .as_ref()
            .map_or(plan.exit_args.as_slice(), |g| g.br_args.as_slice());
        if let Some(hdr_blk) = func.blocks().iter().find(|b| b.id == plan.header_id) {
            let done_lbl = format!("cpush_done_{hid}");
            let end_iv = format!("%cpush_phi_{hid}_{}", plan.iv_param_idx);
            for (i, &arg_v) in exit_vals.iter().enumerate() {
                let vstr = if arg_v == plan.iv_id {
                    end_iv.clone()
                } else if let Some(pi) = hdr_blk.params.iter().position(|p| p.id == arg_v) {
                    if plan.varying_params.contains(&pi) {
                        format!("%cpush_phi_{hid}_{pi}")
                    } else {
                        llvm_val(plan.pre_args[pi], &consts, func)
                    }
                } else {
                    llvm_val(arg_v, &consts, func)
                };
                extra_phi_arms
                    .entry((target_exit_id, i))
                    .or_default()
                    .push((done_lbl.clone(), vstr));
            }
        }
    }
    for (bid, d) in &diamonds {
        for pi in 0..d.then_args.len() {
            extra_phi_arms
                .entry((d.merge_block, pi))
                .or_default()
                .push((
                    format!("dm_merge_{}", bid.0),
                    format!("%dm_arg_{}_{}", bid.0, pi),
                ));
        }
    }
    for plan in versioned_in_order {
        let Some(hdr_blk) = func.blocks().iter().find(|b| b.id == plan.header_id) else {
            continue;
        };
        let Some(IrInstr::CondBr { else_args, .. }) = hdr_blk.instrs.last() else {
            continue;
        };
        let mut hdr_internal: HashSet<ValueId> = hdr_blk.params.iter().map(|p| p.id).collect();
        for i in &hdr_blk.instrs {
            if let Some(r) = i.result() {
                if !consts.contains_key(&r) {
                    hdr_internal.insert(r);
                }
            }
        }
        let hid = plan.header_id.0;
        let map_fast_hdr = |arg: ValueId| -> String {
            if let Some(c) = consts.get(&arg) {
                c.clone()
            } else if hdr_internal.contains(&arg) {
                format!("%fast_v_{}_{}", hid, arg.0)
            } else {
                llvm_val(arg, &consts, func)
            }
        };
        if let Some(ref gce) = plan.gc_edge_exit {
            for (ei, &arg) in gce.br_args.iter().enumerate() {
                extra_phi_arms
                    .entry((gce.real_exit_id, ei))
                    .or_default()
                    .push((format!("fast_exit_{}", hid), map_fast_hdr(arg)));
            }
        } else {
            for (ei, &arg) in else_args.iter().enumerate() {
                extra_phi_arms
                    .entry((plan.exit_id, ei))
                    .or_default()
                    .push((format!("fast_hdr_{}", hid), map_fast_hdr(arg)));
            }
        }
    }

    if wrapper_spec.is_some() {
        match func.blocks()[0].instrs.last() {
            Some(IrInstr::Br { target, .. }) => {
                pred_label_override
                    .entry((*target, entry_id))
                    .or_insert_with(|| "__rw_slow".to_owned());
            }
            Some(IrInstr::CondBr {
                then_block,
                else_block,
                ..
            }) => {
                pred_label_override
                    .entry((*then_block, entry_id))
                    .or_insert_with(|| "__rw_slow".to_owned());
                pred_label_override
                    .entry((*else_block, entry_id))
                    .or_insert_with(|| "__rw_slow".to_owned());
            }
            _ => {}
        }
    }

    let empty_stack_structs: HashSet<ValueId> = HashSet::new();
    let stack_structs = module
        .stack_struct_values
        .get(&func.name)
        .unwrap_or(&empty_stack_structs);
    // A debugger shows a variable by the value it had, so nothing is left out
    // then. The steps of an async function keep their values elsewhere.
    let packed = super::packed_choices::plan(func);
    let field_writes =
        if EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get) || func.name.starts_with("__poll_") {
            super::field_writes::FieldWrites::default()
        } else {
            super::field_writes::field_writes(func, stack_structs)
        };

    let tape_regions = TapeRegions::of(func);
    for block in func.blocks() {
        if !reachable.contains(&block.id) {
            continue;
        }
        let blabel = block_label(block.name.as_deref(), block.id);
        writeln!(out, "{}:", blabel)?;
        if block.id == func.blocks()[0].id {
            packed.enter(out)?;
            if wrapper_spec.is_none()
                && needs_loc_slot(module, func, &scalar_arrays, &unboxed_map_gets)
            {
                writeln!(out, "  store ptr @.iris_src_files, ptr @iris_loc_files")?;
                // This thread's position slot, which the stores below write.
                writeln!(out, "  %__iris_locp = call ptr @iris_loc_slot()")?;
            }
            let mut mval_ids: Vec<u32> = unboxed_map_gets.iter().map(|v| v.0).collect();
            mval_ids.sort_unstable();
            for id in mval_ids {
                writeln!(out, "  %mval_{id} = alloca i64, align 8")?;
            }
            let mut sbuf_ids: Vec<u32> = stack_concats.concats.keys().map(|v| v.0).collect();
            sbuf_ids.sort_unstable();
            for cid in sbuf_ids {
                writeln!(out, "  %sbuf_{} = alloca [64 x i8], align 8", cid)?;
            }
            // A fixed array carried into a block (a loop variable, or a value
            // that joins after an `if`) is copied into storage of its own at
            // the top of the block. Reads reuse one slot per frame, so without
            // the copy a value kept from the previous pass of a loop changed
            // when the same read ran again (#174).
            for b in func.blocks().iter().filter(|b| reachable.contains(&b.id)) {
                if b.id == entry_id {
                    continue;
                }
                for param in &b.params {
                    if let Some((elem, len)) = scalar_array_parts(&param.ty) {
                        let ty = llvm_type_complete(elem)?;
                        for part in ["stage", "slot"] {
                            writeln!(
                                out,
                                "  %v{}_{part} = alloca [{len} x {ty}], align 16",
                                param.id.0
                            )?;
                        }
                    }
                }
            }
            let mut cells = HashSet::new();
            for b in func.blocks().iter().filter(|b| reachable.contains(&b.id)) {
                for instr in &b.instrs {
                    // A list owns the boxed array. Reserve separate storage
                    // for each read, once per frame even inside a loop.
                    if let IrInstr::ListGet {
                        result,
                        elem_ty: IrType::Array { elem, len },
                        ..
                    } = instr
                    {
                        if is_scalar_type(elem) {
                            let ty = llvm_type_complete(elem)?;
                            writeln!(out, "  %v{} = alloca [{len} x {ty}], align 16", result.0)?;
                        }
                    }
                    // A fixed array copied out of a container gets storage
                    // here, once per frame: an alloca at the read itself is
                    // taken again on every pass of a loop and never given
                    // back, so a long loop overflowed the stack (#174).
                    if let Some(r) = instr.result() {
                        if !matches!(instr, IrInstr::ListGet { .. }) {
                            if let Some((elem, len)) =
                                func.value_type(r).and_then(scalar_array_parts)
                            {
                                let ty = llvm_type_complete(elem)?;
                                writeln!(out, "  %ubx_v{} = alloca [{len} x {ty}], align 16", r.0)?;
                                RESERVED_ARRAY_SLOTS.with(|s| s.borrow_mut().insert(r.0));
                            }
                        }
                    }
                    // A tape record passes its parents to the runtime in two
                    // small arrays the call copies. Reserved here, once per
                    // frame: an alloca at the record itself is taken again on
                    // every pass of a loop and never given back, so a long
                    // training loop overflowed the stack (known-issues #173).
                    if let IrInstr::TapeRecord {
                        result, parents, ..
                    } = instr
                    {
                        if !parents.is_empty() {
                            writeln!(
                                out,
                                "  %tape_handles_v{} = alloca [{} x ptr], align 8",
                                result.0,
                                parents.len()
                            )?;
                            writeln!(
                                out,
                                "  %tape_primals_v{} = alloca [{} x double], align 8",
                                result.0,
                                parents.len()
                            )?;
                        }
                    }
                    if let IrInstr::CellNew {
                        result, elem_ty, ..
                    } = instr
                    {
                        // An async function makes a cell again when it goes
                        // on after an `await`.
                        if !cells.insert(*result) {
                            continue;
                        }
                        let ety_s = llvm_type_complete(elem_ty)?;
                        writeln!(
                            out,
                            "  %v{} = alloca {}, align {}",
                            result.0,
                            ety_s,
                            ety_align(elem_ty)
                        )?;
                        if runtime_rc_kind_for_type(elem_ty).is_some() {
                            writeln!(
                                out,
                                "  store ptr null, ptr %v{}, align {}",
                                result.0,
                                ety_align(elem_ty)
                            )?;
                        }
                    } else if let IrInstr::MakeStruct {
                        result,
                        result_ty: IrType::Struct { name, .. },
                        ..
                    } = instr
                    {
                        if stack_structs.contains(result) {
                            writeln!(
                                out,
                                "  %struct_alloc{} = alloca %{}, align 8",
                                result.0, name
                            )?;
                        }
                    }
                }
            }
            tape_regions.begin(out)?;
            if let Some(wspec) = wrapper_spec {
                let list_param = param_ref(&func.params[wspec.param_idx].name);
                let ekind = wspec.elem_kind.runtime_tag();
                let ret_s = llvm_type_complete(&func.return_ty)?;
                let mut worker_args: Vec<String> = Vec::with_capacity(func.params.len() + 1);
                for (i, p) in func.params.iter().enumerate() {
                    if i == wspec.param_idx {
                        worker_args.push("ptr %__rw_data".to_owned());
                        worker_args.push("i64 %__rw_len".to_owned());
                    } else {
                        worker_args.push(format!(
                            "{} {}",
                            llvm_type_complete(&p.ty)?,
                            param_ref(&p.name)
                        ));
                    }
                }
                writeln!(out, "  %__rw_nn = icmp ne ptr {list_param}, null")?;
                writeln!(
                    out,
                    "  %__rw_tx = load i64, ptr @iris_tx_global_depth, align 8, !tbaa !90006"
                )?;
                writeln!(out, "  %__rw_notx = icmp eq i64 %__rw_tx, 0")?;
                writeln!(out, "  %__rw_ok0 = and i1 %__rw_nn, %__rw_notx")?;
                writeln!(
                    out,
                    "  br i1 %__rw_ok0, label %__rw_chk_kind, label %__rw_slow, !prof !90008"
                )?;
                writeln!(out, "__rw_chk_kind:")?;
                writeln!(
                    out,
                    "  %__rw_kp = getelementptr inbounds i8, ptr {list_param}, i64 40"
                )?;
                writeln!(
                    out,
                    "  %__rw_kv = load i8, ptr %__rw_kp, align 1, !tbaa !90004"
                )?;
                writeln!(out, "  %__rw_kok = icmp eq i8 %__rw_kv, {ekind}")?;
                writeln!(
                    out,
                    "  br i1 %__rw_kok, label %__rw_fast, label %__rw_slow, !prof !90008"
                )?;
                writeln!(out, "__rw_fast:")?;
                writeln!(
                    out,
                    "  %__rw_dp = getelementptr inbounds i8, ptr {list_param}, i64 32"
                )?;
                writeln!(
                    out,
                    "  %__rw_data = load ptr, ptr %__rw_dp, align 8, !tbaa !90004"
                )?;
                writeln!(
                    out,
                    "  %__rw_lp = getelementptr inbounds i8, ptr {list_param}, i64 8"
                )?;
                writeln!(
                    out,
                    "  %__rw_len = load i64, ptr %__rw_lp, align 8, !tbaa !90004"
                )?;
                if ret_s == "void" {
                    writeln!(
                        out,
                        "  call void @{}({})",
                        raw_list_worker_name(&func.name),
                        worker_args.join(", ")
                    )?;
                    writeln!(out, "  ret void")?;
                } else {
                    writeln!(
                        out,
                        "  %__rw_ret = call {} @{}({})",
                        ret_s,
                        raw_list_worker_name(&func.name),
                        worker_args.join(", ")
                    )?;
                    writeln!(out, "  ret {} %__rw_ret", ret_s)?;
                }
                writeln!(out, "__rw_slow:")?;
                if needs_loc_slot(module, func, &scalar_arrays, &unboxed_map_gets) {
                    writeln!(out, "  store ptr @.iris_src_files, ptr @iris_loc_files")?;
                    writeln!(out, "  %__iris_locp = call ptr @iris_loc_slot()")?;
                }
            }
        }

        // Capture extraction in the entry block, for both conventions:
        //
        //   lambdas    — signature (ptr %env, args...); captures are
        //                params[0..capture_count] and live in env slot i.
        //   par bodies — signature (i64 %var, ptr %env), fixed by the runtime's
        //                `fn(int64_t, void*)`; param 0 is the loop variable and
        //                the captures are params[1..], in env slot i-1.
        //                See docs/known-issues.md issue 12.
        //
        // Both name the extracted value `%{param.name}`, which is what the rest
        // of the body already refers to.
        let cap_params: Vec<(usize, &crate::ir::function::Param)> =
            if func.name.starts_with("__par_body_") {
                func.params
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(i, p)| (i - 1, p))
                    .collect()
            } else if func.capture_count > 0 {
                func.params
                    .iter()
                    .take(func.capture_count)
                    .enumerate()
                    .collect()
            } else {
                Vec::new()
            };
        if block.id == entry_id && !cap_params.is_empty() {
            for (i, p) in cap_params {
                writeln!(
                    out,
                    "  %__cap_raw_{} = call ptr @iris_closure_get_capture(ptr %env, i32 {})",
                    i, i
                )?;
                match &p.ty {
                    crate::ir::types::IrType::Scalar(crate::ir::types::DType::I64)
                    | crate::ir::types::IrType::Scalar(crate::ir::types::DType::U64)
                    | crate::ir::types::IrType::Scalar(crate::ir::types::DType::USize) => {
                        writeln!(
                            out,
                            "  {} = call i64 @iris_unbox_i64(ptr %__cap_raw_{})",
                            param_ref(&p.name),
                            i
                        )?;
                    }
                    crate::ir::types::IrType::Scalar(
                        dtype @ (crate::ir::types::DType::I32
                        | crate::ir::types::DType::U32
                        | crate::ir::types::DType::I8
                        | crate::ir::types::DType::U8),
                    ) => {
                        let narrow = match dtype {
                            crate::ir::types::DType::I8 | crate::ir::types::DType::U8 => "i8",
                            _ => "i32",
                        };
                        writeln!(
                            out,
                            "  %__cap_i64_{} = call i64 @iris_unbox_i64(ptr %__cap_raw_{})",
                            i, i
                        )?;
                        writeln!(
                            out,
                            "  {} = trunc i64 %__cap_i64_{} to {}",
                            param_ref(&p.name),
                            i,
                            narrow
                        )?;
                    }
                    crate::ir::types::IrType::Scalar(crate::ir::types::DType::F64) => {
                        writeln!(
                            out,
                            "  {} = call double @iris_unbox_f64(ptr %__cap_raw_{})",
                            param_ref(&p.name),
                            i
                        )?;
                    }
                    crate::ir::types::IrType::Scalar(crate::ir::types::DType::F32) => {
                        writeln!(
                            out,
                            "  %__cap_f64_{} = call double @iris_unbox_f64(ptr %__cap_raw_{})",
                            i, i
                        )?;
                        writeln!(
                            out,
                            "  {} = fptrunc double %__cap_f64_{} to float",
                            param_ref(&p.name),
                            i
                        )?;
                    }
                    crate::ir::types::IrType::Scalar(crate::ir::types::DType::Bool) => {
                        writeln!(
                            out,
                            "  %__cap_i32_{} = call i32 @iris_unbox_bool(ptr %__cap_raw_{})",
                            i, i
                        )?;
                        writeln!(
                            out,
                            "  {} = trunc i32 %__cap_i32_{} to i1",
                            param_ref(&p.name),
                            i
                        )?;
                    }
                    crate::ir::types::IrType::Str => {
                        writeln!(
                            out,
                            "  {} = call ptr @iris_unbox_str(ptr %__cap_raw_{})",
                            param_ref(&p.name),
                            i
                        )?;
                    }
                    _ => {
                        // Heap kinds are boxed on the way in (`iris_box_atomic`,
                        // `iris_box_list`, …), so they must be unboxed on the way
                        // out. Returning the box unchanged handed an IrisVal
                        // wrapper to code expecting the payload — e.g.
                        // `iris_atomic_add` received the box and dereferenced the
                        // wrong pointer. See docs/known-issues.md issue 12.
                        if let Some(unbox) = runtime_unbox_helper_for_type(&p.ty) {
                            writeln!(
                                out,
                                "  {} = call ptr @{}(ptr %__cap_raw_{})",
                                param_ref(&p.name),
                                unbox,
                                i
                            )?;
                        } else {
                            writeln!(
                                out,
                                "  {} = call ptr @iris_closure_get_capture(ptr %env, i32 {})",
                                param_ref(&p.name),
                                i
                            )?;
                        }
                    }
                }
            }
        }

        // Phi nodes for non-entry blocks.
        if block.id != entry_id {
            let emit_nonneg_assumes = cfg_preds.get(&block.id).is_some_and(|p| p.len() >= 2);
            let mut nonneg_assume_ids: Vec<ValueId> = Vec::new();
            let mut carried_arrays: Vec<(u32, String, usize)> = Vec::new();
            for (i, param) in block.params.iter().enumerate() {
                let ty_s = llvm_type_complete(&param.ty)?;
                let mut phi_name = format!("%v{}", param.id.0);
                let mut arms: Vec<String> = phi_src
                    .get(&(block.id, i))
                    .map(|srcs| {
                        srcs.iter()
                            .filter(|(pred_id, _)| reachable.contains(pred_id))
                            .map(|(pred_id, v)| {
                                // Use the coerced value name if a phi cast was needed.
                                let vstr = if let Some(cast_name) =
                                    phi_casts.get(&(block.id, i, *pred_id))
                                {
                                    cast_name.clone()
                                } else {
                                    llvm_val(*v, &consts, func)
                                };
                                let pred = pred_label_override
                                    .get(&(block.id, *pred_id))
                                    .cloned()
                                    .unwrap_or_else(|| block_label_by_id(func.blocks(), *pred_id));
                                format!("[ {}, %{} ]", vstr, pred)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if let Some(extras) = extra_phi_arms.get(&(block.id, i)) {
                    for (pred_lbl, vstr) in extras {
                        arms.push(format!("[ {}, %{} ]", vstr, pred_lbl));
                    }
                }
                // Skip phi nodes with no arms (can happen when predecessors
                // were converted to direct returns by the lowerer).
                // Emit a dummy constant so downstream references are satisfied
                // (the block is effectively unreachable in this case).
                if arms.is_empty() {
                    if ty_s == "ptr" {
                        writeln!(
                            out,
                            "  {} = inttoptr i64 0 to ptr  ; unreachable phi stub",
                            phi_name
                        )?;
                    } else if ty_s == "double" || ty_s == "float" {
                        writeln!(
                            out,
                            "  {} = fadd {} 0.0, 0.0  ; unreachable phi stub",
                            phi_name, ty_s
                        )?;
                    } else {
                        // integer types (i1, i32, i64, etc.)
                        writeln!(
                            out,
                            "  {} = add {} 0, 0  ; unreachable phi stub",
                            phi_name, ty_s
                        )?;
                    }
                } else {
                    if let Some((elem, len)) = scalar_array_parts(&param.ty) {
                        phi_name = format!("%v{}_in", param.id.0);
                        carried_arrays.push((param.id.0, llvm_type_complete(elem)?, len));
                    }
                    writeln!(out, "  {} = phi {} {}", phi_name, ty_s, arms.join(", "))?;
                    if emit_nonneg_assumes
                        && param.ty == IrType::Scalar(DType::I64)
                        && nonneg_vals.contains(&param.id)
                        && !phi_casts
                            .keys()
                            .any(|&(bid, pi, _)| bid == block.id && pi == i)
                    {
                        nonneg_assume_ids.push(param.id);
                    }
                }
            }
            // Every incoming array is copied aside before any slot is
            // written, so `a, b = b, a` reads both old values.
            for (id, ety, len) in &carried_arrays {
                writeln!(
                    out,
                    "  %v{id}_end = getelementptr [{len} x {ety}], ptr null, i64 1"
                )?;
                writeln!(out, "  %v{id}_bytes = ptrtoint ptr %v{id}_end to i64")?;
                writeln!(out, "  %v{id}_some = icmp ne ptr %v{id}_in, null")?;
                writeln!(
                    out,
                    "  %v{id}_n = select i1 %v{id}_some, i64 %v{id}_bytes, i64 0"
                )?;
                writeln!(
                    out,
                    "  call void @llvm.memcpy.p0.p0.i64(ptr align 16 %v{id}_stage, ptr %v{id}_in, i64 %v{id}_n, i1 false)"
                )?;
            }
            for (id, ety, len) in &carried_arrays {
                writeln!(
                    out,
                    "  call void @llvm.memcpy.p0.p0.i64(ptr align 16 %v{id}_slot, ptr align 16 %v{id}_stage, i64 %v{id}_n, i1 false)"
                )?;
                writeln!(
                    out,
                    "  %v{id} = getelementptr inbounds [{len} x {ety}], ptr %v{id}_slot, i64 0, i64 0"
                )?;
            }
            for vid in nonneg_assume_ids {
                writeln!(
                    out,
                    "  %nn_chk_{}_{} = icmp sge i64 %v{}, 0",
                    block.id.0, vid.0, vid.0
                )?;
                writeln!(
                    out,
                    "  call void @llvm.assume(i1 %nn_chk_{}_{})",
                    block.id.0, vid.0
                )?;
            }
            if EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get) {
                for param in &block.params {
                    if let Some(name) = &param.name {
                        emit_debug_var_marker(
                            out,
                            func,
                            &consts,
                            &emitted_types,
                            &scalar_arrays,
                            param.id,
                            name,
                        )?;
                    }
                }
            }
        }

        let mut panic_emitted = false; // track if we've already emitted unreachable via Panic
        let debug_locs = EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get);
        // The statement whose position the slot holds, if any; unknown at
        // a block's start, and again after any call.
        let mut loc_stored: Option<u32> = None;
        let error_spans = func.error_spans(block);
        let mut call_loc_checked = false;
        let mut skip_instrs = borrowed_reads.get(&block.id).cloned().unwrap_or_default();
        skip_instrs.extend(field_writes.skip.get(&block.id).into_iter().flatten());
        for (instr_idx, instr) in block.instrs.iter().enumerate() {
            tape_regions.before(block.id.0 as usize, instr_idx, out)?;
            if skip_instrs.contains(&instr_idx) {
                continue;
            }
            match instr {
                IrInstr::ConstStr { result, .. } if state_names.contains(result) => continue,
                IrInstr::ValueToStr { result, .. } if stack_concats.skip_vts.contains(result) => {
                    continue;
                }
                IrInstr::Retain { ptr }
                    if stack_concats.skip_vts.contains(ptr)
                        || stack_concats.concats.contains_key(ptr) =>
                {
                    continue;
                }
                IrInstr::Release { ptr, .. } if stack_concats.skip_vts.contains(ptr) => {
                    continue;
                }
                _ => {}
            }

            let is_rewritten_no_trap = match instr {
                IrInstr::StrConcat { result, .. } => stack_concats.concats.contains_key(result),
                IrInstr::Release { ptr, .. } => stack_concats.concats.contains_key(ptr),
                IrInstr::BinOp { result, .. } => iv_nsw_adds.contains(result),
                _ => false,
            };

            let at = module.source.as_deref().and_then(|src| {
                error_spans[instr_idx].and_then(|byte| src.locate(byte).map(|loc| (byte, loc)))
            });
            let instr_loc = at
                .map(|(_, (file, line, col))| pack_location(file, line, col))
                .unwrap_or(0);
            if module.source.is_some() && !is_rewritten_no_trap {
                if instr_can_fail_or_call(module, func, &scalar_arrays, &unboxed_map_gets, instr) {
                    if let Some((byte, _)) = at {
                        if loc_stored != Some(byte) {
                            writeln!(out, "  store i64 {}, ptr %__iris_locp", instr_loc)?;
                            loc_stored = Some(byte);
                        }
                    }
                } else if instr_loc > 0 && !call_loc_checked {
                    if let IrInstr::Call { callee, .. } = instr {
                        if recursive_fns.contains(callee.as_str()) {
                            writeln!(out, "  call void @__iris_chk_call_loc(i64 {})", instr_loc)?;
                            call_loc_checked = true;
                        }
                    }
                }
                if is_call_like(instr) {
                    loc_stored = None;
                }
            }
            // Skip everything after Panic — unreachable is already emitted as
            // terminator. Non-terminator instructions (e.g. GC release calls
            // inserted between Panic and Return) are dead code and must not
            // appear after `unreachable`, which is invalid LLVM IR.
            if panic_emitted {
                continue;
            }
            if debug_locs {
                if let Some(byte) = func.debug_span(block.id.0, instr_idx) {
                    writeln!(out, "  {DEBUG_LOC_MARKER}{byte}")?;
                }
            }
            // Emit phi coercion casts right before block terminators.
            if matches!(instr, IrInstr::Br { .. } | IrInstr::CondBr { .. }) {
                if let Some(casts) = phi_cast_instrs.get(&block.id) {
                    for cast_instr in casts {
                        writeln!(out, "{}", cast_instr)?;
                    }
                }
            }
            if ends_block_with_unreachable(instr) {
                panic_emitted = true;
            }

            if let Some(role) = array_lanes.get(&(block.id, instr_idx)) {
                super::array_lanes::emit(
                    role,
                    instr,
                    instr_loc,
                    func,
                    out,
                    &|id| llvm_val(id, &consts, func),
                    &mut gep_counter,
                )?;
                continue;
            }

            if let Some(write) = field_writes.writes.get(&(block.id, instr_idx)) {
                let index = match write.place {
                    super::field_writes::Place::Element { index, .. } => Some(coerce_to_type(
                        index,
                        "i64",
                        &consts,
                        func,
                        &emitted_types,
                        &mut gep_counter,
                        out,
                    )?),
                    _ => None,
                };
                let values = super::field_writes::Values {
                    func,
                    consts: &consts,
                    emitted_types: &emitted_types,
                };
                super::field_writes::emit_field_write(
                    out,
                    write,
                    &values,
                    index.as_deref(),
                    instr_loc,
                    &mut gep_counter,
                )?;
                continue;
            }

            let mut coerce = |v: ValueId, ty: &str, out: &mut String| {
                coerce_to_type(v, ty, &consts, func, &emitted_types, &mut gep_counter, out)
            };
            if packed.emit(func, block, instr_idx, &mut coerce, out)? {
                continue;
            }

            // Stack-buffered StrConcat(str, ValueToStr(i64)) and matching Release.
            if let IrInstr::StrConcat { result, .. } = instr {
                if let Some(&(lhs, int_val)) = stack_concats.concats.get(result) {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_str_concat_i64_buf(ptr {}, i64 {}, ptr %sbuf_{}, i64 64)",
                        result.0,
                        llvm_val(lhs, &consts, func),
                        llvm_val(int_val, &consts, func),
                        result.0
                    )?;
                    continue;
                }
            }
            if let IrInstr::Release { ptr, .. } = instr {
                if stack_concats.concats.contains_key(ptr) {
                    writeln!(
                        out,
                        "  call void @iris_str_buf_release(ptr {}, ptr %sbuf_{})",
                        llvm_val(*ptr, &consts, func),
                        ptr.0
                    )?;
                    continue;
                }
            }

            // Ownership-transferring MakeVariant(1 or 2 ptr fields) fusing Retain(result) + Releases(fields).
            if let IrInstr::MakeVariant {
                result,
                variant_idx,
                fields,
                ..
            } = instr
            {
                let eligible_fields = (fields.len() == 1 || fields.len() == 2)
                    && fields.iter().all(|f| {
                        emitted_types.get(f).map(|s| s.as_str()) == Some("ptr")
                            && matches!(
                                inferred_value_type(func, *f, func.value_type(*f)),
                                Some(IrType::Enum { .. })
                            )
                    })
                    && (fields.len() == 1 || fields[0] != fields[1]);
                let next_is_retain = matches!(
                    block.instrs.get(instr_idx + 1),
                    Some(IrInstr::Retain { ptr }) if *ptr == *result
                );
                if eligible_fields && next_is_retain {
                    let mut rel_indices: Vec<Option<usize>> = vec![None; fields.len()];
                    let mut scan_idx = instr_idx + 2;
                    while let Some(IrInstr::Release { ptr, .. }) = block.instrs.get(scan_idx) {
                        for (fi, f) in fields.iter().enumerate() {
                            if rel_indices[fi].is_none() && ptr == f {
                                rel_indices[fi] = Some(scan_idx);
                                break;
                            }
                        }
                        scan_idx += 1;
                    }
                    if rel_indices.iter().all(Option::is_some) {
                        skip_instrs.insert(instr_idx + 1);
                        for r_idx in rel_indices.into_iter().flatten() {
                            skip_instrs.insert(r_idx);
                        }
                        if fields.len() == 1 {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_make_variant_1_owned(i64 {}, ptr {})",
                                result.0,
                                variant_idx,
                                llvm_val(fields[0], &consts, func)
                            )?;
                        } else {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_make_variant_2_owned(i64 {}, ptr {}, ptr {})",
                                result.0,
                                variant_idx,
                                llvm_val(fields[0], &consts, func),
                                llvm_val(fields[1], &consts, func)
                            )?;
                        }
                        continue;
                    }
                }
            }

            // Branchless guarded diamond if-conversion at CondBr.
            if matches!(instr, IrInstr::CondBr { .. }) {
                if let Some(d) = diamonds.get(&block.id) {
                    let bid = block.id.0;
                    let t_blk = func
                        .blocks()
                        .iter()
                        .find(|b| b.id == d.then_block)
                        .expect("diamond then block");
                    let e_blk = func
                        .blocks()
                        .iter()
                        .find(|b| b.id == d.else_block)
                        .expect("diamond else block");
                    let m_blk = func
                        .blocks()
                        .iter()
                        .find(|b| b.id == d.merge_block)
                        .expect("diamond merge block");
                    let even_div_then =
                        d.even_div.and_then(
                            |(x, k, sh, on_t)| if on_t { Some((x, k, sh)) } else { None },
                        );
                    let even_div_else =
                        d.even_div.and_then(
                            |(x, k, sh, on_t)| if !on_t { Some((x, k, sh)) } else { None },
                        );
                    let (ov_t, t_locals) = emit_diamond_speculative_arm(
                        t_blk,
                        &d.then_args,
                        even_div_then,
                        &format!("t{bid}"),
                        &consts,
                        func,
                        &emitted_types,
                        &mut gep_counter,
                        out,
                    )?;
                    let (ov_e, e_locals) = emit_diamond_speculative_arm(
                        e_blk,
                        &d.else_args,
                        even_div_else,
                        &format!("e{bid}"),
                        &consts,
                        func,
                        &emitted_types,
                        &mut gep_counter,
                        out,
                    )?;
                    let cv = llvm_val(d.cond, &consts, func);
                    let tl = block_label_by_id(func.blocks(), d.then_block);
                    let el = block_label_by_id(func.blocks(), d.else_block);
                    let ml = block_label_by_id(func.blocks(), d.merge_block);
                    let dm_ov_cond = if ov_t == "false" && ov_e != "false" {
                        ov_e
                    } else if ov_e == "false" && ov_t != "false" {
                        ov_t
                    } else {
                        writeln!(out, "  %dm_ov_{bid} = select i1 {cv}, i1 {ov_t}, i1 {ov_e}")?;
                        format!("%dm_ov_{bid}")
                    };
                    writeln!(
                        out,
                        "  br i1 {dm_ov_cond}, label %dm_trap_{bid}, label %dm_merge_{bid}, !prof !90007"
                    )?;
                    writeln!(out, "dm_trap_{bid}:")?;
                    writeln!(out, "  br i1 {cv}, label %{tl}, label %{el}")?;
                    writeln!(out, "dm_merge_{bid}:")?;
                    for (pi, mp) in m_blk.params.iter().enumerate() {
                        let ty_s = llvm_type_complete(&mp.ty)?;
                        let tv = t_locals
                            .get(&d.then_args[pi])
                            .cloned()
                            .unwrap_or_else(|| llvm_val(d.then_args[pi], &consts, func));
                        let ev = e_locals
                            .get(&d.else_args[pi])
                            .cloned()
                            .unwrap_or_else(|| llvm_val(d.else_args[pi], &consts, func));
                        writeln!(
                            out,
                            "  %dm_arg_{bid}_{pi} = select i1 {cv}, {ty_s} {tv}, {ty_s} {ev}"
                        )?;
                    }
                    writeln!(out, "  br label %{ml}")?;
                    continue;
                }
            }

            // Single-block inner-loop fast-path versioning at preheader Br.
            if matches!(instr, IrInstr::Br { .. }) {
                if let Some(plan) = versioned_loops.get(&block.id) {
                    emit_versioned_loop(
                        plan,
                        &consts,
                        func,
                        &emitted_types,
                        raw_list_ctx,
                        &mut gep_counter,
                        out,
                    )?;
                    continue;
                }
                if let Some(plan) = counted_push_loops.get(&block.id) {
                    emit_counted_push_loop(
                        plan,
                        raw_list_ctx,
                        &consts,
                        &emitted_types,
                        func,
                        &mut gep_counter,
                        out,
                    )?;
                    continue;
                }
            }

            emit_instr_ir(
                instr,
                instr_idx.checked_sub(1).map(|i| &block.instrs[i]),
                instr_loc,
                &consts,
                func,
                entry_rename,
                raw_list_ctx,
                fn_sigs,
                module,
                &scalar_arrays,
                &bounded_scalar_arrays,
                range_md,
                &unboxed_map_gets,
                &iv_nsw_adds,
                &heap_cells,
                &mut gep_counter,
                str_table,
                &emitted_types,
                &closure_fn_map,
                stack_structs,
                out,
            )?;
            if debug_locs {
                if let Some(name) = instr.result().and_then(|v| func.value_names.get(&v)) {
                    let value = instr.result().expect("named value has a result");
                    emit_debug_var_marker(
                        out,
                        func,
                        &consts,
                        &emitted_types,
                        &scalar_arrays,
                        value,
                        name,
                    )?;
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Boxing helper
// ---------------------------------------------------------------------------

fn runtime_box_helper_for_type(ty: &IrType) -> Option<&'static str> {
    match ty {
        IrType::List(_) => Some("iris_box_list"),
        IrType::Map(_, _) => Some("iris_box_map"),
        IrType::Option(_) => Some("iris_box_option"),
        IrType::ResultType(_, _) => Some("iris_box_result"),
        IrType::Chan(_) => Some("iris_box_chan"),
        IrType::TaskGroup => Some("iris_box_task_group"),
        IrType::Atomic(_) => Some("iris_box_atomic"),
        IrType::Mutex(_) => Some("iris_box_mutex"),
        IrType::Grad(_) => Some("iris_box_grad"),
        IrType::Sparse(_) => Some("iris_box_sparse"),
        IrType::WeakRef(_) => Some("iris_box_weak_ref"),
        IrType::Tensor { .. } => Some("iris_box_tensor"),
        IrType::Task(_) => Some("iris_box_task"),
        _ => None,
    }
}

/// What boxes a value of type `ty` for the text of it (`iris_value_to_str`,
/// `iris_print`), which reads the box's tag.
fn text_box_helper(ty: &IrType) -> Option<&'static str> {
    match ty {
        IrType::Option(_)
        | IrType::ResultType(..)
        | IrType::List(_)
        | IrType::Map(..)
        | IrType::Tensor { .. }
        | IrType::Sparse(_)
        | IrType::Grad(_) => runtime_box_helper_for_type(ty),
        _ => None,
    }
}

/// Box a record value as an `IRIS_TAG_STRUCT` `IrisVal*`.
///
/// A record is emitted natively as a pointer to a flat LLVM struct
/// (`%Point = type { double, double }`). That is *not* an `IrisVal*`, so handing
/// it to a runtime function that walks tagged values makes the walker read the
/// first field's bytes as a tag: `json_stringify(Point { x: 1.5, .. })` returned
/// `4612811918334230528`, the IEEE-754 bit pattern of 1.5. See known-issues #61.
///
/// The runtime's shape for a struct is an `IrisList` of boxed field values —
/// field names are not available at runtime, which is why the JSON keys are
/// numeric indices. Fields are boxed by their own IR type, so a nested record
/// recurses.
fn box_struct_value(
    out: &mut String,
    name: &str,
    fields: &[(String, IrType)],
    base: &str,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    *counter += 1;
    let list = format!("%sbox_l{}", *counter);
    writeln!(out, "  {} = call ptr @iris_list_new()", list)?;
    for (i, (_fname, fty)) in fields.iter().enumerate() {
        let fty_s = llvm_type_complete(fty)?;
        *counter += 1;
        let gep = format!("%sbox_g{}", *counter);
        writeln!(
            out,
            "  {} = getelementptr inbounds %{}, ptr {}, i32 0, i32 {}",
            gep, name, base, i
        )?;
        let boxed = if let Some((elem, len)) = scalar_array_parts(fty) {
            // Stored in place: the box takes its own copy.
            *counter += 1;
            let boxed = format!("%sbox_a{}", *counter);
            let bytes = scalar_array_bytes(elem, len)?;
            writeln!(
                out,
                "  {boxed} = call ptr @iris_box_scalar_array(ptr {gep}, i64 {bytes})"
            )?;
            boxed
        } else {
            *counter += 1;
            let loaded = format!("%sbox_v{}", *counter);
            writeln!(out, "  {} = load {}, ptr {}, align 8", loaded, fty_s, gep)?;
            box_field_value(out, fty, &loaded, counter)?
        };
        writeln!(
            out,
            "  call void @iris_list_push(ptr {}, ptr {})",
            list, boxed
        )?;
    }
    *counter += 1;
    let boxed = format!("%sbox{}", *counter);
    writeln!(out, "  {} = call ptr @iris_box_struct(ptr {})", boxed, list)?;
    Ok(boxed)
}

/// Box one already-loaded field register according to its IR type.
///
/// Kept separate from `box_to_ptr` because that one resolves the type from a
/// `ValueId`, and a field loaded out of a struct has no SSA value of its own.
fn box_field_value(
    out: &mut String,
    ty: &IrType,
    reg: &str,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    let call = |out: &mut String, helper: &str, sig: &str, arg: &str, counter: &mut u32| {
        *counter += 1;
        let b = format!("%sbox_b{}", *counter);
        writeln!(out, "  {} = call ptr @{}({} {})", b, helper, sig, arg)
            .map(|_| b)
            .map_err(CodegenError::from)
    };
    match ty {
        IrType::Struct { name, fields } => box_struct_value(out, name, fields, reg, counter),
        IrType::Scalar(DType::I64) => call(out, "iris_box_i64", "i64", reg, counter),
        IrType::Scalar(DType::U64 | DType::USize) => call(out, "iris_box_u64", "i64", reg, counter),
        IrType::Scalar(DType::I32) => call(out, "iris_box_i32", "i32", reg, counter),
        IrType::Scalar(DType::F64) => call(out, "iris_box_f64", "double", reg, counter),
        IrType::Scalar(DType::F32) => call(out, "iris_box_f32", "float", reg, counter),
        IrType::Scalar(DType::Bool) => {
            *counter += 1;
            let w = format!("%sbox_bw{}", *counter);
            writeln!(out, "  {w} = zext i1 {reg} to i32")?;
            call(out, "iris_box_bool", "i32", &w, counter)
        }
        IrType::Scalar(DType::U32 | DType::U8) => {
            *counter += 1;
            let w = format!("%sbox_w{}", *counter);
            let from = llvm_type_complete(ty)?;
            writeln!(out, "  {} = zext {} {} to i64", w, from, reg)?;
            call(out, "iris_box_i64", "i64", &w, counter)
        }
        IrType::Scalar(DType::I8) => {
            *counter += 1;
            let w = format!("%sbox_w{}", *counter);
            writeln!(out, "  {} = sext i8 {} to i64", w, reg)?;
            call(out, "iris_box_i64", "i64", &w, counter)
        }
        IrType::Str => call(out, "iris_box_str", "ptr", reg, counter),
        // Containers have their own box helper; anything else (a tuple, an enum
        // with payload) is already a tagged `IrisVal*` and is passed through.
        _ => match runtime_box_helper_for_type(ty) {
            Some(h) => call(out, h, "ptr", reg, counter),
            None => Ok(reg.to_owned()),
        },
    }
}

fn runtime_unbox_helper_for_type(ty: &IrType) -> Option<&'static str> {
    match ty {
        IrType::Str => Some("iris_unbox_str"),
        // Nominal records are native LLVM allocations in generated code.
        // `box_to_ptr` wraps them with `iris_box_native_object` whenever they
        // cross a generic pointer boundary (closures, spawn environments), so
        // the receiving side must recover the allocation before emitting field
        // GEPs.  Leaving the IrisVal wrapper in place makes its tag/payload look
        // like record fields and produces address-dependent integer results.
        IrType::Struct { .. } | IrType::TraitObject { .. } => Some("iris_unbox_native_object"),
        // `box_to_ptr` copies a fixed array into a box: a native allocation
        // for scalar elements, a runtime list otherwise.
        IrType::Array { elem, .. } if is_scalar_type(elem) => Some("iris_unbox_native_object"),
        IrType::Array { .. } => Some("iris_unbox_list"),
        IrType::List(_) => Some("iris_unbox_list"),
        IrType::Map(_, _) => Some("iris_unbox_map"),
        IrType::Option(_) => Some("iris_unbox_option"),
        IrType::ResultType(_, _) => Some("iris_unbox_result"),
        IrType::Chan(_) => Some("iris_unbox_chan"),
        IrType::TaskGroup => Some("iris_unbox_task_group"),
        IrType::Atomic(_) => Some("iris_unbox_atomic"),
        IrType::Mutex(_) => Some("iris_unbox_mutex"),
        IrType::Grad(_) => Some("iris_unbox_grad"),
        IrType::Sparse(_) => Some("iris_unbox_sparse"),
        IrType::WeakRef(_) => Some("iris_unbox_weak_ref"),
        IrType::Tensor { .. } => Some("iris_unbox_tensor"),
        IrType::Task(_) => Some("iris_unbox_task"),
        _ => None,
    }
}

pub(super) fn runtime_rc_kind_for_type(ty: &IrType) -> Option<i32> {
    match ty {
        // A record or trait object value is a native LLVM allocation, not an IrisVal box.
        // 13 is IRIS_RC_NATIVE_OBJECT in the runtime.
        IrType::Struct { .. } | IrType::TraitObject { .. } => Some(13),
        IrType::Tuple(elems) if elems.is_empty() => None,
        IrType::Tuple(_) | IrType::Fn { .. } => Some(0),
        IrType::Enum { .. } => Some(0),
        IrType::Array { elem, .. } if !is_scalar_type(elem) => Some(2),
        IrType::Str => Some(1),
        IrType::List(_) => Some(2),
        IrType::Map(_, _) => Some(3),
        IrType::Option(_) => Some(4),
        IrType::ResultType(_, _) => Some(5),
        IrType::Chan(_) => Some(6),
        IrType::Atomic(_) => Some(7),
        IrType::Mutex(_) => Some(8),
        IrType::Grad(_) => Some(9),
        IrType::Sparse(_) => Some(10),
        IrType::TaskGroup => Some(11),
        IrType::WeakRef(_) => Some(12),
        IrType::Tensor { .. } => Some(14),
        IrType::Task(_) => Some(15),
        _ => None,
    }
}

/// Types the GC pass treats as owned fields of a record.
fn native_drop_kind(ty: &IrType) -> Option<i32> {
    runtime_rc_kind_for_type(ty)
}

/// Deterministic LLVM name for a record type's native destructor. A stable
/// FNV-1a suffix avoids both reserved characters in record names and
/// collisions between names that differ only in punctuation.
pub(super) fn native_drop_fn_name(name: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in name.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("__iris_native_drop_{hash:016x}")
}

fn runtime_box_helper_for_value(
    func: &IrFunction,
    value_id: ValueId,
    value_ty: Option<&IrType>,
) -> Option<&'static str> {
    if let Some(ty) = value_ty {
        if let Some(helper) = runtime_box_helper_for_type(ty) {
            return Some(helper);
        }
    }
    for block in func.blocks() {
        for instr in &block.instrs {
            if instr_result_id(instr) != Some(value_id) {
                continue;
            }
            return match instr {
                IrInstr::Call {
                    result_ty: Some(ty),
                    ..
                }
                | IrInstr::CallClosure { result_ty: ty, .. }
                | IrInstr::GetField { result_ty: ty, .. }
                | IrInstr::GetElement { result_ty: ty, .. }
                | IrInstr::OptionUnwrap { result_ty: ty, .. }
                | IrInstr::ResultUnwrap { result_ty: ty, .. }
                | IrInstr::ResultUnwrapErr { result_ty: ty, .. }
                | IrInstr::AtomicLoad { result_ty: ty, .. }
                | IrInstr::CellLoad { result_ty: ty, .. }
                | IrInstr::MutexLock { result_ty: ty, .. } => runtime_box_helper_for_type(ty),
                IrInstr::CallExtern { ret_ty, .. } => runtime_box_helper_for_type(ret_ty),
                IrInstr::ListGet { elem_ty, .. }
                | IrInstr::ListPop { elem_ty, .. }
                | IrInstr::ChanRecv { elem_ty, .. } => runtime_box_helper_for_type(elem_ty),
                IrInstr::MapGet { val_ty, .. } => runtime_box_helper_for_type(val_ty),
                IrInstr::ListNew { .. }
                | IrInstr::MapKeys { .. }
                | IrInstr::MapValues { .. }
                | IrInstr::ListConcat { .. }
                | IrInstr::ListSlice { .. }
                | IrInstr::ProcessArgs { .. } => Some("iris_box_list"),
                IrInstr::MapNew { .. } => Some("iris_box_map"),
                IrInstr::MakeSome { .. } | IrInstr::MakeNone { .. } | IrInstr::EnvVar { .. } => {
                    Some("iris_box_option")
                }
                IrInstr::MakeOk { .. } | IrInstr::MakeErr { .. } => Some("iris_box_result"),
                IrInstr::ChanNew { .. } => Some("iris_box_chan"),
                IrInstr::TaskGroupNew { .. } => Some("iris_box_task_group"),
                IrInstr::AtomicNew { .. } => Some("iris_box_atomic"),
                IrInstr::MutexNew { .. } => Some("iris_box_mutex"),
                IrInstr::MakeGrad { .. } => Some("iris_box_grad"),
                IrInstr::Sparsify { .. } => Some("iris_box_sparse"),
                _ => None,
            };
        }
    }
    None
}

/// If `value_ty` is a scalar or container type requiring boxing, emit a boxing
/// call and return `(ptr_name, true)`. Otherwise already a ptr -> `(value_str, false)`.
fn box_to_ptr(
    out: &mut String,
    func: &IrFunction,
    value_id: ValueId,
    value_str: &str,
    value_ty: Option<&IrType>,
    emitted_ty: Option<&str>,
    counter: &mut u32,
) -> Result<String, CodegenError> {
    box_to_ptr_tracked(
        out, func, value_id, value_str, value_ty, emitted_ty, counter,
    )
    .map(|(s, _)| s)
}

fn box_to_ptr_tracked(
    out: &mut String,
    func: &IrFunction,
    value_id: ValueId,
    value_str: &str,
    value_ty: Option<&IrType>,
    emitted_ty: Option<&str>,
    counter: &mut u32,
) -> Result<(String, bool), CodegenError> {
    let inferred_ty = inferred_value_type(func, value_id, value_ty);
    let value_ty = inferred_ty.as_ref();
    let idx = *counter;
    match value_ty {
        Some(IrType::Scalar(DType::I64)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_i64(i64 {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::I32)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_i32(i32 {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::U64 | DType::USize)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_u64(i64 {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::U32)) => {
            *counter += 1;
            let widened = format!("%box_widen{}", idx);
            writeln!(out, "  {} = zext i32 {} to i64", widened, value_str)?;
            let boxed = format!("%box{}", idx);
            writeln!(out, "  {} = call ptr @iris_box_i64(i64 {})", boxed, widened)?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::I8)) => {
            *counter += 1;
            let widened = format!("%box_widen{}", idx);
            writeln!(out, "  {} = sext i8 {} to i64", widened, value_str)?;
            let boxed = format!("%box{}", idx);
            writeln!(out, "  {} = call ptr @iris_box_i64(i64 {})", boxed, widened)?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::U8)) => {
            *counter += 1;
            let widened = format!("%box_widen{}", idx);
            writeln!(out, "  {} = zext i8 {} to i64", widened, value_str)?;
            let boxed = format!("%box{}", idx);
            writeln!(out, "  {} = call ptr @iris_box_i64(i64 {})", boxed, widened)?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::F64)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_f64(double {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::F32)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_f32(float {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Scalar(DType::Bool)) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(out, "  {boxed}.w = zext i1 {value_str} to i32")?;
            writeln!(out, "  {boxed} = call ptr @iris_box_bool(i32 {boxed}.w)")?;
            Ok((boxed, true))
        }
        Some(IrType::Str) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_str(ptr {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Struct { .. } | IrType::TraitObject { .. }) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_native_object(ptr {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        // A fixed array is a value: the slot (closure capture, list element,
        // spawn environment) gets its own heap copy. A scalar array lives on
        // the stack; its raw address used to go in, and freeing the closure
        // free()d the stack. See known-issues #86.
        Some(IrType::Array { elem, len }) if is_scalar_type(elem) => {
            *counter += 1;
            let ety = llvm_type_complete(elem)?;
            let end = format!("%box_end{}", idx);
            let bytes = format!("%box_bytes{}", idx);
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = getelementptr [{} x {}], ptr null, i64 1",
                end, len, ety
            )?;
            writeln!(out, "  {} = ptrtoint ptr {} to i64", bytes, end)?;
            writeln!(
                out,
                "  {} = call ptr @iris_box_scalar_array(ptr {}, i64 {})",
                boxed, value_str, bytes
            )?;
            Ok((boxed, true))
        }
        Some(IrType::Array { .. }) => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @iris_box_array_list(ptr {})",
                boxed, value_str
            )?;
            Ok((boxed, true))
        }
        Some(ty) if runtime_box_helper_for_type(ty).is_some() => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @{}(ptr {})",
                boxed,
                runtime_box_helper_for_type(ty).unwrap(),
                value_str
            )?;
            Ok((boxed, true))
        }
        _ if runtime_box_helper_for_value(func, value_id, value_ty).is_some() => {
            *counter += 1;
            let boxed = format!("%box{}", idx);
            writeln!(
                out,
                "  {} = call ptr @{}(ptr {})",
                boxed,
                runtime_box_helper_for_value(func, value_id, value_ty).unwrap(),
                value_str
            )?;
            Ok((boxed, true))
        }
        _ => match emitted_ty {
            Some("i64") => {
                *counter += 1;
                let boxed = format!("%box{}", idx);
                writeln!(
                    out,
                    "  {} = call ptr @iris_box_i64(i64 {})",
                    boxed, value_str
                )?;
                Ok((boxed, true))
            }
            Some("i32") => {
                *counter += 1;
                let boxed = format!("%box{}", idx);
                writeln!(
                    out,
                    "  {} = call ptr @iris_box_i32(i32 {})",
                    boxed, value_str
                )?;
                Ok((boxed, true))
            }
            Some("double") => {
                *counter += 1;
                let boxed = format!("%box{}", idx);
                writeln!(
                    out,
                    "  {} = call ptr @iris_box_f64(double {})",
                    boxed, value_str
                )?;
                Ok((boxed, true))
            }
            Some("float") => {
                *counter += 1;
                let boxed = format!("%box{}", idx);
                writeln!(
                    out,
                    "  {} = call ptr @iris_box_f32(float {})",
                    boxed, value_str
                )?;
                Ok((boxed, true))
            }
            Some("i1") => {
                *counter += 1;
                let boxed = format!("%box{}", idx);
                writeln!(out, "  {boxed}.w = zext i1 {value_str} to i32")?;
                writeln!(out, "  {boxed} = call ptr @iris_box_bool(i32 {boxed}.w)")?;
                Ok((boxed, true))
            }
            Some("i8") => {
                *counter += 1;
                let widened = format!("%box_widen{}", idx);
                writeln!(out, "  {} = zext i8 {} to i64", widened, value_str)?;
                let boxed = format!("%box{}", idx);
                writeln!(out, "  {} = call ptr @iris_box_i64(i64 {})", boxed, widened)?;
                Ok((boxed, true))
            }
            _ => {
                // Not a scalar — already a ptr. No boxing needed.
                let _ = value_ty;
                Ok((value_str.to_owned(), false))
            }
        },
    }
}

/// Unbox a raw `IrisVal*` ptr into the result register `%v{result_id}`.
/// For non-scalar types (or when no unbox function exists), keeps it as ptr.
fn unbox_ptr_to_result(
    out: &mut String,
    raw: String, // e.g. "%raw_ouw0"
    result_id: u32,
    result_ty: &IrType,
    counter: &mut u32,
) -> Result<(), CodegenError> {
    match result_ty {
        IrType::Scalar(DType::I64) | IrType::Scalar(DType::U64 | DType::USize) => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_unbox_i64(ptr {})",
                result_id, raw
            )?;
        }
        IrType::Scalar(DType::I32 | DType::U32) => {
            let tmp = format!("%unbox_i64_for_i32_{}", counter);
            *counter += 1;
            writeln!(out, "  {} = call i64 @iris_unbox_i64(ptr {})", tmp, raw)?;
            writeln!(out, "  %v{} = trunc i64 {} to i32", result_id, tmp)?;
        }
        IrType::Scalar(DType::I8 | DType::U8) => {
            let tmp = format!("%unbox_i64_for_i8_{}", counter);
            *counter += 1;
            writeln!(out, "  {} = call i64 @iris_unbox_i64(ptr {})", tmp, raw)?;
            writeln!(out, "  %v{} = trunc i64 {} to i8", result_id, tmp)?;
        }
        IrType::Scalar(DType::F64) => {
            writeln!(
                out,
                "  %v{} = call double @iris_unbox_f64(ptr {})",
                result_id, raw
            )?;
        }
        IrType::Scalar(DType::F32) => {
            // No iris_unbox_f32 — unbox as f64 then truncate.
            let tmp = format!("%unbox_f64_for_f32_{}", counter);
            *counter += 1;
            writeln!(out, "  {} = call double @iris_unbox_f64(ptr {})", tmp, raw)?;
            writeln!(out, "  %v{} = fptrunc double {} to float", result_id, tmp)?;
        }
        IrType::Scalar(DType::Bool) => {
            let tmp = format!("%unbox_bool{}", counter);
            *counter += 1;
            writeln!(out, "  {} = call i32 @iris_unbox_bool(ptr {})", tmp, raw)?;
            writeln!(out, "  %v{} = trunc i32 {} to i1", result_id, tmp)?;
        }
        IrType::Str => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_unbox_str(ptr {})",
                result_id, raw
            )?;
        }
        IrType::Struct { .. } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_unbox_native_object(ptr {})",
                result_id, raw
            )?;
        }
        // A tag-only variant is boxed as an i64 the container owns; take its
        // immediate tag, so it outlives the container (#178). A payload
        // variant comes back as the same heap object.
        IrType::Enum { .. } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_enum_from_box(ptr {})",
                result_id, raw
            )?;
        }
        // An array of scalars is a value that lives on the stack; inside a
        // container (another array, a list, an option, a tuple, a channel) it
        // is a heap copy the container owns. Copy it back to the stack: the
        // address into the box was used after the container's last use had
        // freed it, so `a[2]` of `[[1, 2], [3, 4], [5, 6]]` and `unwrap(o)`
        // of `some([1, 2])` read garbage natively (known-issues #169).
        IrType::Array { elem, len } if is_scalar_type(elem) => {
            let ety = llvm_type_complete(elem)?;
            let n = *counter;
            *counter += 1;
            writeln!(
                out,
                "  %arrsrc{} = call ptr @iris_unbox_native_object(ptr {})",
                n, raw
            )?;
            // The entry block reserves storage for this result (see
            // RESERVED_ARRAY_SLOTS); an alloca here would be taken again on
            // every pass of a loop (#174). Kept only as a fallback.
            if RESERVED_ARRAY_SLOTS.with(|s| s.borrow().contains(&result_id)) {
                writeln!(
                    out,
                    "  %v{} = getelementptr inbounds [{} x {}], ptr %ubx_v{}, i64 0, i64 0",
                    result_id, len, ety, result_id
                )?;
            } else {
                writeln!(
                    out,
                    "  %v{} = alloca [{} x {}], align 16",
                    result_id, len, ety
                )?;
            }
            writeln!(
                out,
                "  %arrend{} = getelementptr [{} x {}], ptr null, i64 1",
                n, len, ety
            )?;
            writeln!(out, "  %arrbytes{n} = ptrtoint ptr %arrend{n} to i64")?;
            writeln!(
                out,
                "  call void @llvm.memcpy.p0.p0.i64(ptr align 16 %v{}, ptr %arrsrc{}, i64 %arrbytes{}, i1 false)",
                result_id, n, n
            )?;
        }
        ty if runtime_unbox_helper_for_type(ty).is_some() => {
            writeln!(
                out,
                "  %v{} = call ptr @{}(ptr {})",
                result_id,
                runtime_unbox_helper_for_type(ty).unwrap(),
                raw
            )?;
        }
        _ => {
            // Non-scalar — already a ptr, use a zero-offset GEP to name it.
            writeln!(
                out,
                "  %v{} = getelementptr i8, ptr {}, i32 0",
                result_id, raw
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Type coercion helper — emit ptrtoint / inttoptr / trunc / zext as needed
// ---------------------------------------------------------------------------

/// If the value's emitted LLVM type differs from `expected_ty`, emit a coercion
/// instruction and return the coerced name. Otherwise return the raw value string.
fn coerce_to_type(
    v: ValueId,
    expected_ty: &str,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<String, CodegenError> {
    let v_str = llvm_val(v, consts, func);
    // Constants: when used in an expected type context we may need to
    // materialize a properly-typed temporary. In particular, LLVM expects
    // `float` constants to be written as hexadecimal float literals; so
    // for inline constants used as `float` we emit a small tmp holding the
    // properly-typed float literal.
    if consts.contains_key(&v) {
        if expected_ty == "float" {
            // Parse stored decimal and produce an f32 hex literal.
            let dv = consts[&v].clone();
            if let Ok(_d) = dv.parse::<f64>() {
                *gep_counter += 1;
                let tmp = format!("%coerce{}", gep_counter);
                // Use fptrunc from a double literal to produce a correctly-typed
                // float value. Decimal double literals are accepted by clang.
                writeln!(out, "  {} = fptrunc double {} to float", tmp, dv)?;
                return Ok(tmp);
            }
            return Ok(v_str);
        }
        return Ok(v_str);
    }
    if let Some(actual_ty) = emitted_types.get(&v) {
        if actual_ty != expected_ty {
            *gep_counter += 1;
            let tmp = format!("%coerce{}", gep_counter);
            // Two sources describe this value's type and they can disagree:
            // `emitted_types` records the LLVM type actually written for the SSA
            // value, while `llvm_type_complete(value_type)` records what the IR
            // type says it should be. The IR type is preferred here because it
            // carries the authoritative float *width* (emitting
            // `fptosi float %x` for a value that is really a double is rejected).
            //
            // But it must not be preferred across the integer/pointer boundary.
            // A tag-only enum is emitted as `i64` while its IrType maps to `ptr`,
            // and trusting the IR type there selected the bitcast fallback,
            // emitting `bitcast ptr %v14 to ptr` for a value that is an i64 —
            // which clang rejects with
            //   '%v14' defined with type 'i64' but expected 'ptr'
            // That is known-issues #2, and it is the same emitted-vs-declared
            // disagreement as #6. When the two disagree about int-vs-pointer, the
            // emitted form is the truth about the operand.
            let actual_ty_str = if let Some(ty) = func.value_type(v) {
                let from_ir = llvm_type_complete(ty).unwrap_or(actual_ty.clone());
                if (from_ir == "ptr") != (actual_ty == "ptr") {
                    actual_ty.clone()
                } else {
                    from_ir
                }
            } else {
                actual_ty.clone()
            };
            if actual_ty_str == "ptr" && expected_ty.starts_with('i') {
                writeln!(out, "  {} = ptrtoint ptr {} to {}", tmp, v_str, expected_ty)?;
            } else if expected_ty == "ptr" && actual_ty_str.starts_with('i') {
                writeln!(out, "  {} = inttoptr {} {} to ptr", tmp, actual_ty, v_str)?;
            } else if actual_ty_str.starts_with('i') && expected_ty.starts_with('i') {
                let src_w = bit_width(&actual_ty_str);
                let dst_w = bit_width(expected_ty);
                if src_w == dst_w {
                    return Ok(v_str);
                }
                let zero_extend_src = matches!(
                    func.value_type(v),
                    Some(IrType::Scalar(
                        DType::U8 | DType::U32 | DType::U64 | DType::USize | DType::Bool
                    ))
                );
                let op = if src_w > dst_w {
                    "trunc"
                } else if zero_extend_src {
                    "zext"
                } else {
                    "sext"
                };
                writeln!(
                    out,
                    "  {} = {} {} {} to {}",
                    tmp, op, actual_ty_str, v_str, expected_ty
                )?;
            } else if (actual_ty == "float" || actual_ty == "double")
                && expected_ty.starts_with('i')
            {
                if expected_ty == "i1" {
                    let zero = "0.0";
                    let cmp = if actual_ty == "float" {
                        format!("fcmp one float {}, {}", v_str, zero)
                    } else {
                        format!("fcmp one double {}, {}", v_str, zero)
                    };
                    writeln!(out, "  {} = {}", tmp, cmp)?;
                } else {
                    // Ensure the operand is represented with the authoritative
                    // FP width (`actual_ty_str`) before performing the
                    // float->int conversion. This avoids emitting e.g.
                    // `fptosi float %x to i64` when `%x` is actually a
                    // `double` value, which clang rejects.
                    let v_use = if actual_ty != &actual_ty_str {
                        *gep_counter += 1;
                        let tmp2 = format!("%coerce{}", *gep_counter);
                        if actual_ty == "double" && actual_ty_str == "float" {
                            writeln!(out, "  {} = fptrunc double {} to float", tmp2, v_str)?;
                        } else if actual_ty == "float" && actual_ty_str == "double" {
                            writeln!(out, "  {} = fpext float {} to double", tmp2, v_str)?;
                        } else {
                            writeln!(
                                out,
                                "  {} = bitcast {} {} to {}",
                                tmp2, actual_ty, v_str, actual_ty_str
                            )?;
                        }
                        tmp2
                    } else {
                        v_str
                    };
                    writeln!(
                        out,
                        "  {} = fptosi {} {} to {}",
                        tmp, actual_ty_str, v_use, expected_ty
                    )?;
                }
            } else if actual_ty.starts_with('i')
                && (expected_ty == "float" || expected_ty == "double")
            {
                let signed = !matches!(
                    func.value_type(v),
                    Some(IrType::Scalar(
                        DType::U8 | DType::U32 | DType::U64 | DType::USize | DType::Bool
                    ))
                );
                let op = if signed { "sitofp" } else { "uitofp" };
                writeln!(
                    out,
                    "  {} = {op} {} {} to {}",
                    tmp, actual_ty_str, v_str, expected_ty
                )?;
            } else if actual_ty == "float" && expected_ty == "double" {
                writeln!(out, "  {} = fpext float {} to double", tmp, v_str)?;
            } else if actual_ty == "double" && expected_ty == "float" {
                writeln!(out, "  {} = fptrunc double {} to float", tmp, v_str)?;
            } else {
                writeln!(
                    out,
                    "  {} = bitcast {} {} to {}",
                    tmp, actual_ty_str, v_str, expected_ty
                )?;
            }
            return Ok(tmp);
        }
    }
    Ok(v_str)
}

fn coerce_scalar_to_f64(
    v: ValueId,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<String, CodegenError> {
    let v_str = llvm_val(v, consts, func);
    match func.value_type(v) {
        Some(IrType::Scalar(DType::F64)) => Ok(v_str),
        Some(IrType::Scalar(DType::F32)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            if consts.contains_key(&v) {
                writeln!(out, "  {} = fadd double {}, 0.0", tmp, v_str)?;
            } else {
                writeln!(out, "  {} = fpext float {} to double", tmp, v_str)?;
            }
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::I64)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = sitofp i64 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::I32)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = sitofp i32 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::I8)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = sitofp i8 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::U8)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = uitofp i8 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::U32)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = uitofp i32 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(IrType::Scalar(DType::U64 | DType::USize)) => {
            *gep_counter += 1;
            let tmp = format!("%coerce_f64{}", gep_counter);
            writeln!(out, "  {} = uitofp i64 {} to double", tmp, v_str)?;
            Ok(tmp)
        }
        Some(other) => Err(CodegenError::Unsupported {
            backend: "llvm".into(),
            detail: format!("reverse-mode AD expects scalar parents, got {}", other),
        }),
        None => Err(CodegenError::Unsupported {
            backend: "llvm".into(),
            detail: format!(
                "reverse-mode AD could not determine the type of value {}",
                v.0
            ),
        }),
    }
}

fn emit_zero_value(
    result: ValueId,
    emitted_types: &HashMap<ValueId, String>,
    out: &mut String,
) -> Result<(), CodegenError> {
    match emitted_types
        .get(&result)
        .map(|s| s.as_str())
        .unwrap_or("i1")
    {
        "double" => writeln!(out, "  %v{} = fadd double 0.0, 0.0", result.0)?,
        "float" => writeln!(out, "  %v{} = fadd float 0.0, 0.0", result.0)?,
        "ptr" => writeln!(out, "  %v{} = inttoptr i64 0 to ptr", result.0)?,
        ty if ty.starts_with('i') => writeln!(out, "  %v{} = add {} 0, 0", result.0, ty)?,
        _ => writeln!(out, "  %v{} = add i1 0, 0", result.0)?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Instruction emission
// ---------------------------------------------------------------------------

/// Check if an einsum notation represents a standard matmul pattern.
/// Matches: "mk,kn->mn", "ij,jk->ik", or any 2-char,2-char->2-char where
/// the inner index is contracted.
pub(crate) fn is_matmul_notation(notation: &str) -> bool {
    let parts: Vec<&str> = notation.split("->").collect();
    if parts.len() != 2 {
        return false;
    }
    let inputs: Vec<&str> = parts[0].split(',').collect();
    if inputs.len() != 2 {
        return false;
    }
    let lhs: Vec<char> = inputs[0].chars().collect();
    let rhs: Vec<char> = inputs[1].chars().collect();
    let out: Vec<char> = parts[1].chars().collect();
    // Standard matmul: lhs=[a,b], rhs=[b,c], out=[a,c]
    lhs.len() == 2
        && rhs.len() == 2
        && out.len() == 2
        && lhs[1] == rhs[0]
        && out[0] == lhs[0]
        && out[1] == rhs[1]
}

pub(super) fn coerce_llvm_store_val(
    out: &mut String,
    store_val: &str,
    actual: &str,
    expected: &str,
    gep_counter: &mut u32,
) -> Result<String, CodegenError> {
    if actual != expected {
        if expected == "ptr" && actual.starts_with('i') {
            *gep_counter += 1;
            let tmp = format!("%fcoerce{}", gep_counter);
            writeln!(out, "  {} = inttoptr {} {} to ptr", tmp, actual, store_val)?;
            return Ok(tmp);
        }
        if actual == "ptr" && expected.starts_with('i') {
            *gep_counter += 1;
            let tmp = format!("%fcoerce{}", gep_counter);
            writeln!(
                out,
                "  {} = ptrtoint ptr {} to {}",
                tmp, store_val, expected
            )?;
            return Ok(tmp);
        }
    }
    Ok(store_val.to_owned())
}

/// Whether `id` is an `i64` that the generated code holds as one, not boxed.
fn is_atomic_i64(func: &IrFunction, id: ValueId) -> bool {
    matches!(func.value_type(id), Some(IrType::Atomic(inner)) if **inner == IrType::Scalar(DType::I64))
}

fn is_plain_i64(func: &IrFunction, id: ValueId, emitted_types: &HashMap<ValueId, String>) -> bool {
    let ty = inferred_value_type(func, id, func.value_type(id));
    ty == Some(IrType::Scalar(DType::I64))
        && emitted_types
            .get(&id)
            .is_none_or(|emitted| emitted == "i64")
}

#[allow(clippy::too_many_arguments)]
fn emit_instr_ir(
    instr: &IrInstr,
    previous: Option<&IrInstr>,
    instr_loc: i64,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    entry_rename: Option<(&str, &str)>,
    raw_list_ctx: Option<&RawListWorkerCtx<'_>>,
    fn_sigs: &HashMap<String, (String, Vec<String>)>,
    module: &IrModule,
    scalar_arrays: &HashSet<ValueId>,
    bounded_scalar_arrays: &HashMap<ValueId, i64>,
    range_md: &mut std::collections::BTreeMap<i64, u32>,
    unboxed_map_gets: &HashSet<ValueId>,
    iv_nsw_adds: &HashSet<ValueId>,
    heap_cells: &[(ValueId, i32)],
    gep_counter: &mut u32,
    str_table: &HashMap<String, usize>,
    emitted_types: &HashMap<ValueId, String>,
    closure_fn_map: &HashMap<ValueId, String>,
    stack_structs: &HashSet<ValueId>,
    out: &mut String,
) -> Result<(), CodegenError> {
    let val = |v: ValueId| llvm_val(v, consts, func);

    match instr {
        // Constants are inlined at use sites.
        IrInstr::ConstFloat { .. } | IrInstr::ConstInt { .. } | IrInstr::ConstBool { .. } => {}

        IrInstr::BinOp {
            result,
            op,
            lhs,
            rhs,
            ty,
        } => {
            let comparison_op = matches!(
                op,
                BinOp::CmpEq
                    | BinOp::CmpNe
                    | BinOp::CmpLt
                    | BinOp::CmpLe
                    | BinOp::CmpGt
                    | BinOp::CmpGe
            );
            let lhs_inferred_ty = inferred_value_type(func, *lhs, func.value_type(*lhs));
            let rhs_inferred_ty = inferred_value_type(func, *rhs, func.value_type(*rhs));
            let semantic_operand_ty_owned = lhs_inferred_ty
                .as_ref()
                .filter(|t| !matches!(t, IrType::Infer))
                .cloned()
                .or_else(|| rhs_inferred_ty.clone())
                .or(lhs_inferred_ty);
            let semantic_operand_ty = semantic_operand_ty_owned.as_ref();
            // String comparison: use iris_str_eq / iris_str_cmp (pointer comparison is wrong).
            let lhs_ety = emitted_types.get(lhs).map(|s| s.as_str());
            let rhs_ety = emitted_types.get(rhs).map(|s| s.as_str());
            // Aggregates are also emitted as `ptr`, so "both operands are ptr"
            // is not evidence of a string. Treating it as one sent struct
            // pointers into `iris_str_eq`, which `strcmp`s raw struct memory:
            // `P { x: 1, y: 2 }` and `P { x: 1, y: 3 }` both read as the
            // one-byte string "" (the first field, then its zero padding)
            // and compared **equal**. A silent wrong answer, and the opposite
            // of the truth. See known-issues #26.
            let unknown_semantic_ty = matches!(semantic_operand_ty, None | Some(IrType::Infer));
            let is_str_cmp = semantic_operand_ty == Some(&IrType::Str)
                || (unknown_semantic_ty
                    && lhs_ety == Some("ptr")
                    && rhs_ety == Some("ptr")
                    && matches!(op, BinOp::CmpEq | BinOp::CmpNe));

            // Structural equality for records, enums, and collections.
            if matches!(op, BinOp::CmpEq | BinOp::CmpNe) {
                if let Some(sty @ IrType::Struct { .. }) = semantic_operand_ty {
                    let lv =
                        coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    let rv =
                        coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    let eq = emit_struct_eq(sty, &lv, &rv, gep_counter, out)?;
                    if *op == BinOp::CmpEq {
                        writeln!(out, "  %v{} = and i1 {}, true", result.0, eq)?;
                    } else {
                        writeln!(out, "  %v{} = xor i1 {}, true", result.0, eq)?;
                    }
                    // Result type is recorded by the shared comparison path,
                    // same as every other `i1`-producing compare.
                    return Ok(());
                } else if matches!(semantic_operand_ty, Some(IrType::Enum { .. }))
                    && lhs_ety == Some("i64")
                    && rhs_ety == Some("i64")
                {
                    let lv =
                        coerce_to_type(*lhs, "i64", consts, func, emitted_types, gep_counter, out)?;
                    let rv =
                        coerce_to_type(*rhs, "i64", consts, func, emitted_types, gep_counter, out)?;
                    let pred = if *op == BinOp::CmpEq { "eq" } else { "ne" };
                    writeln!(out, "  %v{} = icmp {} i64 {}, {}", result.0, pred, lv, rv)?;
                    return Ok(());
                } else if let Some((eq_fn, prefix)) = match semantic_operand_ty {
                    Some(IrType::List(_)) => Some(("iris_list_eq", "list")),
                    Some(IrType::Map(_, _)) => Some(("iris_map_eq", "map")),
                    Some(IrType::Option(_)) => Some(("iris_option_eq", "opt")),
                    Some(IrType::ResultType(_, _)) => Some(("iris_result_eq", "res")),
                    Some(IrType::Enum { .. }) => Some(("iris_enum_eq", "enum")),
                    _ => None,
                } {
                    let lv =
                        coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    let rv =
                        coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    if *op == BinOp::CmpEq {
                        writeln!(
                            out,
                            "  %v{} = call i1 @{}(ptr {}, ptr {})",
                            result.0, eq_fn, lv, rv
                        )?;
                    } else {
                        let tmp = format!("%{prefix}_eq_tmp{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call i1 @{}(ptr {}, ptr {})",
                            tmp, eq_fn, lv, rv
                        )?;
                        writeln!(out, "  %v{} = xor i1 {}, true", result.0, tmp)?;
                    }
                    return Ok(());
                }
            }
            if is_str_cmp && matches!(op, BinOp::CmpEq | BinOp::CmpNe) {
                let lv =
                    coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                let rv =
                    coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                if *op == BinOp::CmpEq {
                    writeln!(
                        out,
                        "  %v{} = call i1 @iris_str_eq(ptr {}, ptr {})",
                        result.0, lv, rv
                    )?;
                } else {
                    let tmp = format!("%str_eq_tmp{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(
                        out,
                        "  {} = call i1 @iris_str_eq(ptr {}, ptr {})",
                        tmp, lv, rv
                    )?;
                    writeln!(out, "  %v{} = xor i1 {}, true", result.0, tmp)?;
                }
                // skip the rest of BinOp handling
            } else if is_str_cmp
                && matches!(
                    op,
                    BinOp::CmpLt | BinOp::CmpLe | BinOp::CmpGt | BinOp::CmpGe
                )
            {
                let lv =
                    coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                let rv =
                    coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                let cmp_tmp = format!("%str_cmp_tmp{}", gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {} = call i64 @iris_str_cmp(ptr {}, ptr {})",
                    cmp_tmp, lv, rv
                )?;
                let llvm_pred = match op {
                    BinOp::CmpLt => "slt",
                    BinOp::CmpLe => "sle",
                    BinOp::CmpGt => "sgt",
                    BinOp::CmpGe => "sge",
                    _ => unreachable!(),
                };
                writeln!(
                    out,
                    "  %v{} = icmp {} i64 {}, 0",
                    result.0, llvm_pred, cmp_tmp
                )?;
            } else {
                let lhs_ty = func.value_type(*lhs);
                let rhs_ty = func.value_type(*rhs);
                let is_grad = matches!(ty, IrType::Grad(_))
                    || matches!(lhs_ty, Some(IrType::Grad(_)))
                    || matches!(rhs_ty, Some(IrType::Grad(_)));
                let is_sparse = matches!(ty, IrType::Sparse(_))
                    || matches!(lhs_ty, Some(IrType::Sparse(_)))
                    || matches!(rhs_ty, Some(IrType::Sparse(_)));
                let is_tensor = matches!(ty, IrType::Tensor { .. })
                    || matches!(lhs_ty, Some(IrType::Tensor { .. }))
                    || matches!(rhs_ty, Some(IrType::Tensor { .. }));
                let is_list = matches!(ty, IrType::List(_))
                    || matches!(lhs_ty, Some(IrType::List(_)))
                    || matches!(rhs_ty, Some(IrType::List(_)));

                if !comparison_op && is_grad {
                    // A number made a dual number is this operation's alone.
                    let mut promoted: Vec<String> = Vec::new();
                    let lv = if matches!(lhs_ty, Some(IrType::Grad(_))) {
                        coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?
                    } else {
                        let d = coerce_to_type(
                            *lhs,
                            "double",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        let p = format!("%grad_prom_l{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_make_grad(double {}, double 0.0)",
                            p, d
                        )?;
                        writeln!(out, "  call void @iris_retain_kind(ptr {}, i32 9)", p)?;
                        promoted.push(p.clone());
                        p
                    };
                    let rv = if matches!(rhs_ty, Some(IrType::Grad(_))) {
                        coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?
                    } else {
                        let d = coerce_to_type(
                            *rhs,
                            "double",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        let p = format!("%grad_prom_r{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_make_grad(double {}, double 0.0)",
                            p, d
                        )?;
                        writeln!(out, "  call void @iris_retain_kind(ptr {}, i32 9)", p)?;
                        promoted.push(p.clone());
                        p
                    };
                    let fn_name = match op {
                        BinOp::Add => "iris_grad_add",
                        BinOp::Sub => "iris_grad_sub",
                        BinOp::Mul => "iris_grad_mul",
                        BinOp::Div => "iris_grad_div",
                        _ => {
                            return Err(CodegenError::Unsupported {
                                backend: "llvm".into(),
                                detail: format!(
                                    "binary operation {:?} on grad<T> is not supported",
                                    op
                                ),
                            });
                        }
                    };
                    writeln!(
                        out,
                        "  %v{} = call ptr @{}(ptr {}, ptr {})",
                        result.0, fn_name, lv, rv
                    )?;
                    for p in promoted {
                        writeln!(out, "  call void @iris_release_kind(ptr {}, i32 9)", p)?;
                    }
                    return Ok(());
                } else if !comparison_op && is_sparse {
                    match op {
                        BinOp::Add | BinOp::Sub => {
                            let lv = coerce_to_type(
                                *lhs,
                                "ptr",
                                consts,
                                func,
                                emitted_types,
                                gep_counter,
                                out,
                            )?;
                            let rv = coerce_to_type(
                                *rhs,
                                "ptr",
                                consts,
                                func,
                                emitted_types,
                                gep_counter,
                                out,
                            )?;
                            let fn_name = if *op == BinOp::Add {
                                "iris_sparse_add"
                            } else {
                                "iris_sparse_sub"
                            };
                            writeln!(
                                out,
                                "  %v{} = call ptr @{}(ptr {}, ptr {})",
                                result.0, fn_name, lv, rv
                            )?;
                            return Ok(());
                        }
                        BinOp::Mul => {
                            let (sparse, by) = match lhs_ty {
                                Some(IrType::Sparse(_)) => (*lhs, *rhs),
                                _ => (*rhs, *lhs),
                            };
                            let whole = matches!(
                                func.value_type(sparse),
                                Some(IrType::Sparse(of))
                                    if matches!(**of, IrType::Scalar(d) if !d.is_float())
                            );
                            let (name, wide) = if whole {
                                ("iris_sparse_mul_int", "i64")
                            } else {
                                ("iris_sparse_mul_scalar", "double")
                            };
                            let mut passed = |v, to| {
                                coerce_to_type(v, to, consts, func, emitted_types, gep_counter, out)
                            };
                            let (sparse, by) = (passed(sparse, "ptr")?, passed(by, wide)?);
                            writeln!(
                                out,
                                "  %v{} = call ptr @{name}(ptr {sparse}, {wide} {by})",
                                result.0
                            )?;
                            return Ok(());
                        }
                        _ => {}
                    }
                } else if !comparison_op && is_tensor {
                    if matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div) {
                        let lv = coerce_to_type(
                            *lhs,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        let rv = coerce_to_type(
                            *rhs,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        let fn_name = match op {
                            BinOp::Add => "iris_tensor_add",
                            BinOp::Sub => "iris_tensor_sub",
                            BinOp::Mul => "iris_tensor_mul",
                            BinOp::Div => "iris_tensor_div",
                            _ => unreachable!(),
                        };
                        writeln!(
                            out,
                            "  %v{} = call ptr @{}(ptr {}, ptr {})",
                            result.0, fn_name, lv, rv
                        )?;
                        return Ok(());
                    }
                } else if !comparison_op && is_list && *op == BinOp::Add {
                    let lv =
                        coerce_to_type(*lhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    let rv =
                        coerce_to_type(*rhs, "ptr", consts, func, emitted_types, gep_counter, out)?;
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_list_concat(ptr {}, ptr {})",
                        result.0, lv, rv
                    )?;
                    return Ok(());
                }

                let ty_s = if comparison_op {
                    lhs_ety
                        .or(rhs_ety)
                        .map(str::to_owned)
                        .or_else(|| {
                            semantic_operand_ty
                                .and_then(|operand_ty| llvm_type_complete(operand_ty).ok())
                        })
                        .unwrap_or_else(|| "i1".to_owned())
                } else {
                    llvm_type_complete(semantic_operand_ty.unwrap_or(ty))?
                };
                // Coerce both operands to the expected type.
                let lv =
                    coerce_to_type(*lhs, &ty_s, consts, func, emitted_types, gep_counter, out)?;
                let rv =
                    coerce_to_type(*rhs, &ty_s, consts, func, emitted_types, gep_counter, out)?;
                if ty_s == "ptr"
                    && matches!(
                        op,
                        BinOp::Add
                            | BinOp::Sub
                            | BinOp::Mul
                            | BinOp::Div
                            | BinOp::FloorDiv
                            | BinOp::Mod
                            | BinOp::Pow
                    )
                {
                    return Err(CodegenError::Unsupported {
                        backend: "native".into(),
                        detail: format!(
                            "arithmetic ({:?}) on an unsupported pointer/heap type is not implemented by \
                             the native backend. Use the interpreter (--emit eval).",
                            op
                        ),
                    });
                }

                let is_float = ty_s == "float" || ty_s == "double";
                // `f32` / `f64`: the intrinsic suffix for this float width.
                let fsfx = if ty_s == "float" { "f32" } else { "f64" };
                // `bool` too: `true` is the `i1` 1, which a signed compare
                // reads as -1, so `false < true` was false (known-issues #157).
                let unsigned_operand = matches!(
                    semantic_operand_ty,
                    Some(IrType::Scalar(
                        DType::U8 | DType::U32 | DType::U64 | DType::USize | DType::Bool
                    ))
                );
                let const_safe_div = consts
                    .get(rhs)
                    .and_then(|s| s.parse::<i64>().ok())
                    .is_some_and(|d| d != 0 && d != -1);
                let llvm_op = match (op, is_float) {
                    (BinOp::Add, true) => format!("fadd {} {}, {}", ty_s, lv, rv),
                    (BinOp::Sub, true) => format!("fsub {} {}, {}", ty_s, lv, rv),
                    (BinOp::Mul, true) => format!("fmul {} {}, {}", ty_s, lv, rv),
                    (BinOp::Div, true) => format!("fdiv {} {}, {}", ty_s, lv, rv),
                    // Overflow and division by zero stop the program with
                    // E0409/E0402, at the width of the type, as in the
                    // interpreter (`ir::ints`): the plain instruction would
                    // wrap, and an `sdiv` by zero is undefined behaviour.
                    (BinOp::Add, false) if ty_s == "i64" && iv_nsw_adds.contains(result) => {
                        format!("add nsw i64 {}, {}", lv, rv)
                    }
                    (BinOp::Div, false) if const_safe_div => {
                        let inst = if unsigned_operand { "udiv" } else { "sdiv" };
                        format!("{inst} {ty_s} {lv}, {rv}")
                    }
                    (BinOp::Mod, false) if const_safe_div => {
                        let inst = if unsigned_operand { "urem" } else { "srem" };
                        format!("{inst} {ty_s} {lv}, {rv}")
                    }
                    (
                        BinOp::Add
                        | BinOp::Sub
                        | BinOp::Mul
                        | BinOp::Div
                        | BinOp::FloorDiv
                        | BinOp::Mod,
                        false,
                    ) => {
                        let kind = int_kind(ty, "arithmetic")?;
                        let name = match op {
                            BinOp::Add => "add",
                            BinOp::Sub => "sub",
                            BinOp::Mul => "mul",
                            BinOp::Div => "div",
                            BinOp::FloorDiv => "floordiv",
                            _ => "rem",
                        };
                        format!(
                            "call {ty_s} @__iris_chk_{name}_{}({ty_s} {lv}, {ty_s} {rv}, i64 {instr_loc})",
                            kind.name
                        )
                    }
                    (BinOp::FloorDiv, true) => {
                        let q = format!("%fdiv{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(out, "  {q} = fdiv {ty_s} {lv}, {rv}")?;
                        format!("call {ty_s} @llvm.floor.{fsfx}({ty_s} {q})")
                    }
                    (BinOp::Mod, true) => format!("frem {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpEq, true) => format!("fcmp oeq {} {}, {}", ty_s, lv, rv),
                    // Unordered: NaN != NaN, as in the interpreter.
                    (BinOp::CmpNe, true) => format!("fcmp une {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpLt, true) => format!("fcmp olt {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpLe, true) => format!("fcmp ole {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpGt, true) => format!("fcmp ogt {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpGe, true) => format!("fcmp oge {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpEq, false) => format!("icmp eq {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpNe, false) => format!("icmp ne {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpLt, false) if unsigned_operand => {
                        format!("icmp ult {} {}, {}", ty_s, lv, rv)
                    }
                    (BinOp::CmpLe, false) if unsigned_operand => {
                        format!("icmp ule {} {}, {}", ty_s, lv, rv)
                    }
                    (BinOp::CmpGt, false) if unsigned_operand => {
                        format!("icmp ugt {} {}, {}", ty_s, lv, rv)
                    }
                    (BinOp::CmpGe, false) if unsigned_operand => {
                        format!("icmp uge {} {}, {}", ty_s, lv, rv)
                    }
                    (BinOp::CmpLt, false) => format!("icmp slt {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpLe, false) => format!("icmp sle {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpGt, false) => format!("icmp sgt {} {}, {}", ty_s, lv, rv),
                    (BinOp::CmpGe, false) => format!("icmp sge {} {}, {}", ty_s, lv, rv),
                    (BinOp::Pow, true) => {
                        format!("call {ty_s} @llvm.pow.{fsfx}({ty_s} {lv}, {ty_s} {rv})")
                    }
                    (BinOp::Pow, false) => {
                        let kind = int_kind(ty, "pow")?;
                        let (mut a, mut b) = (lv, rv);
                        if ty_s != "i64" {
                            let n = *gep_counter;
                            *gep_counter += 1;
                            let ext = kind.widen();
                            writeln!(out, "  %powa{n} = {ext} {ty_s} {a} to i64")?;
                            writeln!(out, "  %powb{n} = {ext} {ty_s} {b} to i64")?;
                            (a, b) = (format!("%powa{n}"), format!("%powb{n}"));
                        }
                        let call = format!(
                            "call i64 @iris_pow_int(i64 {a}, i64 {b}, i32 {})",
                            kind.code
                        );
                        if ty_s == "i64" {
                            call
                        } else {
                            let wide = format!("%powr{}", gep_counter);
                            *gep_counter += 1;
                            writeln!(out, "  {wide} = {call}")?;
                            format!("trunc i64 {wide} to {ty_s}")
                        }
                    }
                    (BinOp::Min, true) => {
                        format!("call {ty_s} @llvm.minnum.{fsfx}({ty_s} {lv}, {ty_s} {rv})")
                    }
                    (BinOp::Max, true) => {
                        format!("call {ty_s} @llvm.maxnum.{fsfx}({ty_s} {lv}, {ty_s} {rv})")
                    }
                    (BinOp::Min | BinOp::Max, false) => {
                        let f = match (op, unsigned_operand) {
                            (BinOp::Min, false) => "smin",
                            (BinOp::Min, true) => "umin",
                            (_, false) => "smax",
                            (_, true) => "umax",
                        };
                        format!("call {ty_s} @llvm.{f}.{ty_s}({ty_s} {lv}, {ty_s} {rv})")
                    }
                    (BinOp::BitAnd, false) => format!("and {} {}, {}", ty_s, lv, rv),
                    (BinOp::BitOr, false) => format!("or {} {}, {}", ty_s, lv, rv),
                    (BinOp::BitXor, false) => format!("xor {} {}, {}", ty_s, lv, rv),
                    // The amount is taken modulo the width, as in the
                    // interpreter (`wrapping_shl`); LLVM makes a shift by the
                    // width or more poison.
                    (BinOp::Shl | BinOp::Shr, false) => {
                        let amount = format!("%shamt{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {amount} = and {ty_s} {rv}, {}",
                            bit_width(&ty_s).saturating_sub(1)
                        )?;
                        let inst = match (op, unsigned_operand) {
                            (BinOp::Shl, _) => "shl",
                            (_, true) => "lshr",
                            _ => "ashr",
                        };
                        format!("{inst} {ty_s} {lv}, {amount}")
                    }
                    (BinOp::WrapAdd, false) => format!("add {} {}, {}", ty_s, lv, rv),
                    (BinOp::WrapSub, false) => format!("sub {} {}, {}", ty_s, lv, rv),
                    (BinOp::WrapMul, false) => format!("mul {} {}, {}", ty_s, lv, rv),
                    _ => {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: format!(
                                "unsupported binary operation {:?} (float={})",
                                op, is_float
                            ),
                        });
                    }
                };
                writeln!(out, "  %v{} = {}", result.0, llvm_op)?;
            } // end else (non-string-comparison BinOp)
        }

        IrInstr::UnaryOp {
            result,
            op,
            operand,
            ty,
        } => {
            let ty_s = llvm_type_complete(ty)?;
            let ov = coerce_to_type(
                *operand,
                &ty_s,
                consts,
                func,
                emitted_types,
                gep_counter,
                out,
            )?;
            let is_float = matches!(ty, IrType::Scalar(DType::F32 | DType::F64));
            let fsfx = if ty_s == "float" { "f32" } else { "f64" };
            let operand_ty = func.value_type(*operand);
            let is_grad =
                matches!(ty, IrType::Grad(_)) || matches!(operand_ty, Some(IrType::Grad(_)));
            let is_tensor = matches!(ty, IrType::Tensor { .. })
                || matches!(operand_ty, Some(IrType::Tensor { .. }));
            match op {
                ScalarUnaryOp::Neg if is_grad => {
                    let ov_ptr = coerce_to_type(
                        *operand,
                        "ptr",
                        consts,
                        func,
                        emitted_types,
                        gep_counter,
                        out,
                    )?;
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_grad_neg(ptr {})",
                        result.0, ov_ptr
                    )?;
                }
                ScalarUnaryOp::Neg if is_tensor => {
                    let ov_ptr = coerce_to_type(
                        *operand,
                        "ptr",
                        consts,
                        func,
                        emitted_types,
                        gep_counter,
                        out,
                    )?;
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_tensor_neg(ptr {})",
                        result.0, ov_ptr
                    )?;
                }
                ScalarUnaryOp::Neg if is_float => {
                    writeln!(out, "  %v{} = fneg {} {}", result.0, ty_s, ov)?;
                }
                ScalarUnaryOp::Neg => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @__iris_chk_sub_{}({ty_s} 0, {ty_s} {ov}, i64 {instr_loc})",
                        result.0,
                        int_kind(ty, "negation")?.name
                    )?;
                }
                ScalarUnaryOp::Not => {
                    writeln!(out, "  %v{} = xor i1 {}, true", result.0, ov)?;
                }
                ScalarUnaryOp::Sqrt => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.sqrt.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Abs if is_float => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.fabs.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Abs => {
                    let kind = int_kind(ty, "abs")?;
                    if kind.signed {
                        writeln!(
                            out,
                            "  %v{} = call {ty_s} @__iris_chk_abs_{}({ty_s} {ov}, i64 {instr_loc})",
                            result.0, kind.name
                        )?;
                    } else {
                        writeln!(out, "  %v{} = add {ty_s} {ov}, 0", result.0)?;
                    }
                }
                ScalarUnaryOp::Floor => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.floor.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Ceil => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.ceil.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::BitNot => {
                    writeln!(out, "  %v{} = xor {} {}, -1", result.0, ty_s, ov)?;
                }
                ScalarUnaryOp::Sin => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.sin.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Cos => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.cos.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Tan if ty_s == "float" => {
                    writeln!(out, "  %v{} = call float @tanf(float {})", result.0, ov)?;
                }
                ScalarUnaryOp::Tan => {
                    writeln!(out, "  %v{} = call double @tan(double {})", result.0, ov)?;
                }
                ScalarUnaryOp::Exp => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.exp.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Log => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.log.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Log2 => {
                    writeln!(
                        out,
                        "  %v{} = call {ty_s} @llvm.log2.{fsfx}({ty_s} {ov})",
                        result.0
                    )?;
                }
                ScalarUnaryOp::Round => {
                    // Prefer standard C `round`/`roundf` functions instead of
                    // LLVM intrinsics to avoid linker issues with intrinsics.
                    if ty_s == "double" {
                        writeln!(out, "  %v{} = call double @round(double {})", result.0, ov)?;
                    } else if ty_s == "float" {
                        writeln!(out, "  %v{} = call float @roundf(float {})", result.0, ov)?;
                    } else {
                        writeln!(
                            out,
                            "  %v{} = call {} @llvm.round.f64({} {})",
                            result.0, ty_s, ty_s, ov
                        )?;
                    }
                }
                // -1, 0 or 1 in the operand's own type; 0 for NaN.
                ScalarUnaryOp::Sign => {
                    let (pos, neg, mid) = (
                        format!("%sgnp{}", gep_counter),
                        format!("%sgnn{}", gep_counter),
                        format!("%sgnm{}", gep_counter),
                    );
                    *gep_counter += 1;
                    let (one, minus, zero) = if is_float {
                        ("1.0", "-1.0", "0.0")
                    } else {
                        ("1", "-1", "0")
                    };
                    if is_float {
                        writeln!(out, "  {pos} = fcmp ogt {ty_s} {ov}, 0.0")?;
                        writeln!(out, "  {neg} = fcmp olt {ty_s} {ov}, 0.0")?;
                    } else {
                        let signed = int_kind(ty, "sign")?.signed;
                        let above = if signed { "sgt" } else { "ugt" };
                        let below = if signed { "slt" } else { "ult" };
                        writeln!(out, "  {pos} = icmp {above} {ty_s} {ov}, 0")?;
                        writeln!(out, "  {neg} = icmp {below} {ty_s} {ov}, 0")?;
                    }
                    writeln!(
                        out,
                        "  {mid} = select i1 {neg}, {ty_s} {minus}, {ty_s} {zero}"
                    )?;
                    writeln!(
                        out,
                        "  %v{} = select i1 {pos}, {ty_s} {one}, {ty_s} {mid}",
                        result.0
                    )?;
                }
            }
        }

        IrInstr::Cast {
            result,
            operand,
            from_ty,
            to_ty,
        } => {
            let ov = val(*operand);
            let from_s = llvm_type_complete(from_ty)?;
            let to_s = llvm_type_complete(to_ty)?;
            // If we know the emitted LLVM type for the operand, prefer that
            // when emitting cast instructions — this prevents generating
            // ops that use the wrong floating-point width for the operand.
            let mut actual_from_s = emitted_types
                .get(operand)
                .cloned()
                .unwrap_or_else(|| from_s.clone());
            // Prefer the authoritative IR value type when available to avoid
            // emitting casts with the wrong source width (e.g., using
            // `float` when the actual value is `double`).
            if let Some(fty) = func.value_type(*operand) {
                if let Ok(s) = llvm_type_complete(fty) {
                    actual_from_s = s;
                }
            }
            let is_from_float = matches!(from_ty, IrType::Scalar(DType::F32 | DType::F64));
            let is_to_float = matches!(to_ty, IrType::Scalar(DType::F32 | DType::F64));
            let is_from_int = matches!(
                from_ty,
                IrType::Scalar(
                    DType::I8
                        | DType::U8
                        | DType::I32
                        | DType::U32
                        | DType::I64
                        | DType::U64
                        | DType::USize
                        | DType::Bool
                )
            );
            let is_to_int = matches!(
                to_ty,
                IrType::Scalar(
                    DType::I8
                        | DType::U8
                        | DType::I32
                        | DType::U32
                        | DType::I64
                        | DType::U64
                        | DType::USize
                        | DType::Bool
                )
            );
            let is_from_f64 = matches!(from_ty, IrType::Scalar(DType::F64));
            let is_to_f64 = matches!(to_ty, IrType::Scalar(DType::F64));
            if from_ty == to_ty {
                writeln!(
                    out,
                    "  %v{} = bitcast {} {} to {}",
                    result.0, from_s, ov, to_s
                )?;
            } else if is_from_float && is_to_int {
                let ov_coerced = coerce_to_type(
                    *operand,
                    &from_s,
                    consts,
                    func,
                    emitted_types,
                    gep_counter,
                    out,
                )?;
                // Saturating, NaN to 0: the interpreter's `as`.
                let unsigned_to = matches!(
                    to_ty,
                    IrType::Scalar(DType::U8 | DType::U32 | DType::U64 | DType::USize)
                );
                if matches!(to_ty, IrType::Scalar(DType::Bool)) {
                    writeln!(
                        out,
                        "  %v{} = fcmp une {} {}, 0.0",
                        result.0, from_s, ov_coerced
                    )?;
                } else {
                    let f = if unsigned_to { "fptoui" } else { "fptosi" };
                    let fsfx = if from_s == "float" { "f32" } else { "f64" };
                    writeln!(
                        out,
                        "  %v{} = call {to_s} @llvm.{f}.sat.{to_s}.{fsfx}({from_s} {ov_coerced})",
                        result.0
                    )?;
                }
            } else if is_from_int && is_to_float {
                let ov_coerced = coerce_to_type(
                    *operand,
                    &from_s,
                    consts,
                    func,
                    emitted_types,
                    gep_counter,
                    out,
                )?;
                let unsigned_from = matches!(
                    from_ty,
                    IrType::Scalar(
                        DType::U8 | DType::U32 | DType::U64 | DType::USize | DType::Bool
                    )
                );
                let f = if unsigned_from { "uitofp" } else { "sitofp" };
                writeln!(
                    out,
                    "  %v{} = {f} {} {} to {}",
                    result.0, from_s, ov_coerced, to_s
                )?;
            } else if is_from_float && is_to_float {
                if !is_from_f64 && is_to_f64 {
                    // If the operand is an inline constant, emit it directly
                    // as a double literal.  LLVM does not accept decimal float
                    // literals that are not exactly representable in f32.
                    if consts.contains_key(operand) {
                        let dv = consts[operand].clone();
                        writeln!(out, "  %v{} = fadd double {}, -0.0", result.0, dv)?;
                    } else {
                        // Use the actual operand type when emitting the FP
                        // extension instruction.
                        if actual_from_s == "float" && to_s == "double" {
                            writeln!(out, "  %v{} = fpext float {} to double", result.0, ov)?;
                        } else {
                            writeln!(
                                out,
                                "  %v{} = fpext {} {} to {}",
                                result.0, actual_from_s, ov, to_s
                            )?;
                        }
                    }
                } else {
                    writeln!(
                        out,
                        "  %v{} = fptrunc {} {} to {}",
                        result.0, from_s, ov, to_s
                    )?;
                }
            } else if is_from_int && is_to_int {
                let ov_coerced = coerce_to_type(
                    *operand,
                    &from_s,
                    consts,
                    func,
                    emitted_types,
                    gep_counter,
                    out,
                )?;
                let src_w = bit_width(&from_s);
                let dst_w = bit_width(&to_s);
                if src_w == dst_w {
                    writeln!(
                        out,
                        "  %v{} = bitcast {} {} to {}",
                        result.0, from_s, ov_coerced, to_s
                    )?;
                } else {
                    let zero_extend_src = matches!(
                        from_ty,
                        IrType::Scalar(
                            DType::U8 | DType::U32 | DType::U64 | DType::USize | DType::Bool
                        )
                    );
                    if to_s == "i1" {
                        // `2 to bool` is true; its lowest bit is not.
                        writeln!(
                            out,
                            "  %v{} = icmp ne {} {}, 0",
                            result.0, from_s, ov_coerced
                        )?;
                    } else if src_w > dst_w {
                        writeln!(
                            out,
                            "  %v{} = trunc {} {} to {}",
                            result.0, from_s, ov_coerced, to_s
                        )?;
                    } else if zero_extend_src {
                        writeln!(
                            out,
                            "  %v{} = zext {} {} to {}",
                            result.0, from_s, ov_coerced, to_s
                        )?;
                    } else {
                        writeln!(
                            out,
                            "  %v{} = sext {} {} to {}",
                            result.0, from_s, ov_coerced, to_s
                        )?;
                    }
                }
            } else {
                writeln!(
                    out,
                    "  %v{} = bitcast {} {} to {}",
                    result.0, from_s, ov, to_s
                )?;
            }
        }

        IrInstr::Return { values } => {
            for &(cell_id, kind) in heap_cells {
                *gep_counter += 1;
                let cell_val = format!("%cell_ret_{}", gep_counter);
                writeln!(
                    out,
                    "  {} = load ptr, ptr %v{}, align 8",
                    cell_val, cell_id.0
                )?;
                writeln!(
                    out,
                    "  call void @iris_release_kind(ptr {}, i32 {})",
                    cell_val, kind
                )?;
            }
            if values.is_empty() {
                // If the function has a non-void return type but the IR
                // produced an empty return (common for if-else branches that
                // don't explicitly return), emit a zero/null return value
                // instead of `ret void` which would be invalid LLVM IR.
                let ret_ty = llvm_type_complete(&func.return_ty)?;
                if ret_ty == "void" {
                    writeln!(out, "  ret void")?;
                } else if ret_ty == "ptr" {
                    writeln!(out, "  ret ptr null")?;
                } else if ret_ty.starts_with('i') {
                    writeln!(out, "  ret {} 0", ret_ty)?;
                } else if ret_ty == "double" || ret_ty == "float" {
                    writeln!(out, "  ret {} 0.0", ret_ty)?;
                } else {
                    writeln!(out, "  ret {} zeroinitializer", ret_ty)?;
                }
            } else {
                let v_id = values[0];
                let v = val(v_id);
                if let Some((elem, len)) = scalar_array_parts(&func.return_ty) {
                    let block = emit_returned_array(out, &v, elem, len, gep_counter)?;
                    writeln!(out, "  ret ptr {block}")?;
                    return Ok(());
                }
                let ty_s = llvm_type_complete(&func.return_ty)?;
                // Check for type mismatch between emitted value and return type.
                if let Some(actual_ty) = emitted_types.get(&v_id) {
                    if *actual_ty != ty_s && !consts.contains_key(&v_id) {
                        *gep_counter += 1;
                        let cast_name = format!("%ret_cast{}", gep_counter);
                        if actual_ty == "ptr" && ty_s.starts_with('i') {
                            writeln!(out, "  {} = ptrtoint ptr {} to {}", cast_name, v, ty_s)?;
                        } else if ty_s == "ptr" && actual_ty.starts_with('i') {
                            writeln!(out, "  {} = inttoptr {} {} to ptr", cast_name, actual_ty, v)?;
                        } else {
                            writeln!(
                                out,
                                "  {} = bitcast {} {} to {}",
                                cast_name, actual_ty, v, ty_s
                            )?;
                        }
                        writeln!(out, "  ret {} {}", ty_s, cast_name)?;
                        return Ok(());
                    }
                }
                writeln!(out, "  ret {} {}", ty_s, v)?;
            }
        }

        IrInstr::Br { target, .. } => {
            let lbl = block_label_by_id(func.blocks(), *target);
            writeln!(out, "  br label %{}", lbl)?;
        }

        IrInstr::CondBr {
            cond,
            then_block,
            else_block,
            ..
        } => {
            let cv = val(*cond);
            let tl = block_label_by_id(func.blocks(), *then_block);
            let el = block_label_by_id(func.blocks(), *else_block);
            writeln!(out, "  br i1 {}, label %{}, label %{}", cv, tl, el)?;
        }

        // ── Typed user-defined function calls ─────────────────────────────
        IrInstr::Call {
            result,
            callee,
            args,
            result_ty,
        } => {
            let raw_spec_call = raw_list_ctx.and_then(|ctx| {
                ctx.all_specs.get(callee).and_then(|cspec| {
                    (args.get(cspec.param_idx) == Some(&ctx.list_vid)).then_some(cspec)
                })
            });
            let raw_callee_owned = raw_spec_call.map(|_| raw_list_worker_name(callee));
            let callee_name = raw_callee_owned.as_deref().unwrap_or_else(|| {
                entry_rename
                    .and_then(|(orig, llvm)| if *callee == orig { Some(llvm) } else { None })
                    .unwrap_or(callee)
            });
            if let Some((ret_s, param_ss)) = fn_sigs.get(callee) {
                // Build typed arg list, inserting coercions when the actual
                // LLVM type of a value differs from the callee's parameter type.
                let mut typed_args: Vec<String> = Vec::with_capacity(args.len() + 1);
                for (pi, (a, expected_ty)) in args.iter().zip(param_ss.iter()).enumerate() {
                    if raw_spec_call.is_some_and(|cs| cs.param_idx == pi) {
                        typed_args.push("ptr %__raw_data".to_owned());
                        typed_args.push("i64 %__raw_len".to_owned());
                        continue;
                    }
                    let actual_ty = emitted_types
                        .get(a)
                        .cloned()
                        .or_else(|| func.value_type(*a).and_then(|t| llvm_type_complete(t).ok()))
                        .unwrap_or_else(|| expected_ty.clone());
                    let v = val(*a);
                    if actual_ty != *expected_ty {
                        // Need a coercion.
                        let tmp = format!("%cast{}", gep_counter);
                        *gep_counter += 1;
                        if actual_ty == "ptr" && expected_ty == "i64" {
                            writeln!(out, "  {} = ptrtoint ptr {} to i64", tmp, v)?;
                        } else if actual_ty == "i64" && expected_ty == "ptr" {
                            writeln!(out, "  {} = inttoptr i64 {} to ptr", tmp, v)?;
                        } else if actual_ty == "ptr" && expected_ty == "i32" {
                            writeln!(out, "  {} = ptrtoint ptr {} to i32", tmp, v)?;
                        } else if actual_ty == "i32" && expected_ty == "ptr" {
                            writeln!(out, "  {} = inttoptr i32 {} to ptr", tmp, v)?;
                        } else if (actual_ty == "i64" && expected_ty == "i1")
                            || (actual_ty == "i1" && expected_ty == "i64")
                            || (actual_ty == "i32" && expected_ty == "i64")
                            || (actual_ty == "i64" && expected_ty == "i32")
                        {
                            // integer truncation/extension
                            let op = if bit_width(&actual_ty) > bit_width(expected_ty) {
                                "trunc"
                            } else {
                                "zext"
                            };
                            writeln!(
                                out,
                                "  {} = {} {} {} to {}",
                                tmp, op, actual_ty, v, expected_ty
                            )?;
                        } else {
                            writeln!(
                                out,
                                "  {} = bitcast {} {} to {}",
                                tmp, actual_ty, v, expected_ty
                            )?;
                        }
                        typed_args.push(format!("{} {}", expected_ty, tmp));
                    } else {
                        typed_args.push(format!("{} {}", expected_ty, v));
                    }
                }
                let array = module
                    .function_by_name(callee)
                    .and_then(|f| scalar_array_parts(&f.return_ty));
                if let Some((elem, len)) = array {
                    *gep_counter += 1;
                    let block = format!("%arr_got{gep_counter}");
                    writeln!(
                        out,
                        "  {block} = call ptr @{callee_name}({})",
                        typed_args.join(", ")
                    )?;
                    match result {
                        Some(r) => emit_received_array(out, r.0, &block, elem, len)?,
                        None => emit_free_returned_array(out, &block)?,
                    }
                } else if let Some(r) = result {
                    writeln!(
                        out,
                        "  %v{} = call {} @{}({})",
                        r.0,
                        ret_s,
                        callee_name,
                        typed_args.join(", ")
                    )?;
                } else {
                    writeln!(
                        out,
                        "  call {} @{}({})",
                        ret_s,
                        callee_name,
                        typed_args.join(", ")
                    )?;
                }
            } else {
                // Unknown callee (runtime intrinsic) — opaque call.
                let ret_ty_s = result_ty
                    .as_ref()
                    .and_then(|t| llvm_type_complete(t).ok())
                    .unwrap_or_else(|| "ptr".to_owned());
                let args_str: Vec<String> =
                    args.iter().map(|a| format!("ptr {}", val(*a))).collect();
                if let Some(r) = result {
                    writeln!(
                        out,
                        "  %v{} = call {} @{}({})",
                        r.0,
                        ret_ty_s,
                        callee_name,
                        args_str.join(", ")
                    )?;
                } else {
                    writeln!(out, "  call void @{}({})", callee_name, args_str.join(", "))?;
                }
            }
        }

        // ── Struct ops ─────────────────────────────────────────────────────
        IrInstr::MakeStruct {
            result,
            fields,
            result_ty,
        } => {
            if let IrType::Struct {
                name,
                fields: field_tys,
            } = result_ty
            {
                // Heap-allocate struct so it survives function returns.
                let struct_ty = format!("%{}", name);
                if !stack_structs.contains(result) {
                    // Compute struct size via GEP-from-null trick.
                    writeln!(
                        out,
                        "  %struct_sz{r} = getelementptr {sty}, ptr null, i32 1",
                        r = result.0,
                        sty = struct_ty
                    )?;
                    writeln!(
                        out,
                        "  %struct_bytes{r} = ptrtoint ptr %struct_sz{r} to i64",
                        r = result.0
                    )?;
                    writeln!(out, "  call void @iris_set_alloc_site(i64 {instr_loc})")?;
                    writeln!(
                        out,
                        "  %struct_alloc{r} = call ptr @iris_alloc_bytes(i64 %struct_bytes{r})",
                        r = result.0
                    )?;
                    // Give the runtime a type-aware destructor so this record's
                    // owned fields are released when its last reference is gone.
                    writeln!(
                        out,
                        "  call void @iris_register_native_drop(ptr %struct_alloc{r}, ptr @{drop})",
                        r = result.0,
                        drop = native_drop_fn_name(name)
                    )?;
                }
                for (i, (fv, (_, fty))) in fields.iter().zip(field_tys.iter()).enumerate() {
                    let fty_s = llvm_type_complete(fty)?;
                    let gep_name = format!("%sgep{}_{}", result.0, i);
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds {}, ptr %struct_alloc{}, i32 0, i32 {}",
                        gep_name, struct_ty, result.0, i
                    )?;

                    // The value's *emitted* type is authoritative for the store,
                    // not the declared field type — the two disagree for a
                    // tag-only `choice`. `MakeVariant` emits a bare `i64` tag
                    // when the variant carries no payload, while
                    // `llvm_type_complete` maps every enum to `ptr`: it is a free
                    // function with no `IrModule` access, so it cannot tell a
                    // tag-only enum from a payload-carrying one (payload info
                    // lives in `IrModule.enum_defs`, not in `IrType::Enum`).
                    //
                    // Storing the i64 into the ptr-typed slot emitted
                    // `store ptr %v0, ...` for an i64 value and clang rejected the
                    // module. Coercing here keeps the slot consistently `ptr`,
                    // which is what `GetField` already loads it as. See
                    // docs/known-issues.md issue 6.
                    let mut store_val = val(*fv);
                    if let Some((elem, len)) = scalar_array_parts(fty) {
                        emit_array_copy(out, &gep_name, &store_val, elem, len)?;
                        continue;
                    }
                    let actual_ty = emitted_types.get(fv).cloned().or_else(|| {
                        func.value_type(*fv)
                            .and_then(|t| llvm_type_complete(t).ok())
                    });
                    if let Some(actual) = actual_ty {
                        store_val =
                            coerce_llvm_store_val(out, &store_val, &actual, &fty_s, gep_counter)?;
                    }

                    writeln!(
                        out,
                        "  store {} {}, ptr {}, align 8",
                        fty_s, store_val, gep_name
                    )?;
                }
                // Use the malloc'd pointer directly as the struct value.
                writeln!(
                    out,
                    "  %v{r} = getelementptr inbounds {sty}, ptr %struct_alloc{r}, i32 0",
                    r = result.0,
                    sty = struct_ty
                )?;
            } else {
                let mut args_str: Vec<String> = Vec::with_capacity(fields.len());
                for f in fields {
                    let fv = val(*f);
                    let fty = func.value_type(*f);
                    let ptr_f = box_to_ptr(
                        out,
                        func,
                        *f,
                        &fv,
                        fty,
                        emitted_types.get(f).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    args_str.push(format!("ptr {}", ptr_f));
                }
                writeln!(
                    out,
                    "  %v{} = call ptr (i32, ...) @iris_make_struct(i32 {}, {})",
                    result.0,
                    fields.len(),
                    args_str.join(", ")
                )?;
            }
        }

        IrInstr::GetField {
            result,
            base,
            field_index,
            result_ty,
        } => {
            let bv = val(*base);
            // Try to determine struct type from value type.
            let base_ty = inferred_value_type(func, *base, func.value_type(*base));
            if let Some(IrType::Struct {
                name,
                fields: field_tys,
            }) = base_ty.as_ref()
            {
                let struct_ty = format!("%{}", name);
                let fty_s = llvm_type_complete(result_ty)?;
                let gep_name = format!("%fgep{}_{}", result.0, field_index);
                writeln!(
                    out,
                    "  {} = getelementptr inbounds {}, ptr {}, i32 0, i32 {}",
                    gep_name, struct_ty, bv, field_index
                )?;
                let _ = field_tys; // suppress unused warning
                if let Some((elem, len)) = scalar_array_parts(result_ty) {
                    if ARRAY_VIEWS.with(|v| v.borrow().contains(result)) {
                        writeln!(
                            out,
                            "  %v{} = getelementptr i8, ptr {gep_name}, i64 0",
                            result.0
                        )?;
                    } else {
                        emit_array_result(out, result.0, &gep_name, elem, len)?;
                    }
                    return Ok(());
                }
                writeln!(
                    out,
                    "  %v{} = load {}, ptr {}, align 8",
                    result.0, fty_s, gep_name
                )?;
            } else {
                let raw = format!("%raw_gf{}", gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {} = call ptr @iris_get_field(ptr {}, i32 {})",
                    raw, bv, field_index
                )?;
                unbox_ptr_to_result(out, raw, result.0, result_ty, gep_counter)?;
            }
        }

        // ── Enum ops ───────────────────────────────────────────────────────
        IrInstr::MakeVariant {
            result,
            variant_idx,
            fields,
            ..
        } => {
            if fields.is_empty() {
                // Tag-only variants are represented as immediate tags.
                writeln!(out, "  %v{} = add i64 0, {}", result.0, variant_idx)?;
            } else {
                let mut field_ptrs = Vec::with_capacity(fields.len());
                for f in fields {
                    let fv = val(*f);
                    let fty = func.value_type(*f);
                    // A choice without a payload is only its number: every one of them
                    // shares a box that is never freed.
                    if matches!(fty, Some(IrType::Enum { .. }))
                        && emitted_types.get(f).map(|s| s.as_str()) == Some("i64")
                    {
                        let unit = format!("%unit{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(out, "  {unit} = call ptr @iris_unit_variant(i64 {fv})")?;
                        field_ptrs.push(unit);
                        continue;
                    }
                    let ptr_f = box_to_ptr(
                        out,
                        func,
                        *f,
                        &fv,
                        fty,
                        emitted_types.get(f).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    field_ptrs.push(ptr_f);
                }
                if field_ptrs.len() == 1 {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_make_variant_1(i64 {}, ptr {})",
                        result.0, variant_idx, field_ptrs[0]
                    )?;
                } else if field_ptrs.len() == 2 {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_make_variant_2(i64 {}, ptr {}, ptr {})",
                        result.0, variant_idx, field_ptrs[0], field_ptrs[1]
                    )?;
                } else {
                    let args_str: Vec<String> =
                        field_ptrs.iter().map(|p| format!("ptr {p}")).collect();
                    writeln!(
                        out,
                        "  %v{} = call ptr (i64, i32, ...) @iris_make_variant(i64 {}, i32 {}, {})",
                        result.0,
                        variant_idx,
                        fields.len(),
                        args_str.join(", ")
                    )?;
                }
            }
        }

        IrInstr::SwitchVariant {
            scrutinee,
            arms,
            default_block,
        } => {
            let sv = val(*scrutinee);
            let scrutinee_emitted_ty = emitted_types.get(scrutinee).map(|s| s.as_str());
            let tag_val = if scrutinee_emitted_ty == Some("ptr") {
                let raw_tag = format!("%tag_{}", gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {} = call i64 @__iris_get_variant_tag_fast(ptr {})",
                    raw_tag, sv
                )?;
                raw_tag
            } else {
                sv
            };

            let blocks = func.blocks();
            let default = default_block
                .map(|bb| format!("label %{}", block_label_by_id(blocks, bb)))
                .unwrap_or_else(|| {
                    arms.first()
                        .map(|(_, bb)| format!("label %{}", block_label_by_id(blocks, *bb)))
                        .unwrap_or_else(|| "label %unreachable".to_owned())
                });
            write!(out, "  switch i64 {}, {} [", tag_val, default)?;
            for (idx, bb) in arms {
                write!(
                    out,
                    " i64 {}, label %{}",
                    idx,
                    block_label_by_id(blocks, *bb)
                )?;
            }
            writeln!(out, " ]")?;
        }

        IrInstr::ExtractVariantField {
            result,
            operand,
            field_idx,
            result_ty,
            ..
        } => {
            // A tag-only variant of a payload-carrying enum (`Shape.Dot`) is an
            // immediate `i64` tag, which the runtime accepts cast to a pointer.
            // The extraction is emitted in every payload arm of a `when`, so it
            // meets such a tag even though that arm never runs for it.
            let mut operand_ref = val(*operand);
            if emitted_types.get(operand).map(|s| s.as_str()) == Some("i64") {
                let cast = format!("%evf_tag_{}", gep_counter);
                *gep_counter += 1;
                writeln!(out, "  {} = inttoptr i64 {} to ptr", cast, operand_ref)?;
                operand_ref = cast;
            }
            let raw = format!("%raw_evf_{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @__iris_extract_variant_field_fast(ptr {}, i64 {})",
                raw, operand_ref, field_idx
            )?;
            unbox_ptr_to_result(out, raw, result.0, result_ty, gep_counter)?;
        }

        // ── Tuple ops ──────────────────────────────────────────────────────
        IrInstr::MakeTuple {
            result, elements, ..
        } => {
            if elements.is_empty() {
                writeln!(out, "  %v{} = getelementptr i8, ptr null, i32 0", result.0)?;
            } else {
                let mut args_str: Vec<String> = Vec::with_capacity(elements.len());
                for e in elements {
                    let ev = val(*e);
                    let ety = func.value_type(*e);
                    let ptr_e = box_to_ptr(
                        out,
                        func,
                        *e,
                        &ev,
                        ety,
                        emitted_types.get(e).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    args_str.push(format!("ptr {}", ptr_e));
                }
                writeln!(
                    out,
                    "  %v{} = call ptr (i32, ...) @iris_make_tuple(i32 {}, {})",
                    result.0,
                    elements.len(),
                    args_str.join(", ")
                )?;
            }
        }

        IrInstr::GetElement {
            result,
            base,
            index,
            result_ty,
        } => {
            let raw = format!("%raw_ge{}", gep_counter);
            *gep_counter += 1;
            // Coerce the base: a tuple whose type never fully resolved can reach
            // here emitted as `i64`, and `iris_get_element(ptr, i32)` then gets
            // an integer -- invalid IR. Third site needing this, after
            // `GetVariantTag` and `ListLen` (#51, #55).
            let bv = coerce_to_type(*base, "ptr", consts, func, emitted_types, gep_counter, out)?;
            writeln!(
                out,
                "  {} = call ptr @iris_get_element(ptr {}, i32 {})",
                raw, bv, index
            )?;
            unbox_ptr_to_result(out, raw, result.0, result_ty, gep_counter)?;
        }

        // ── Array ops ─────────────────────────────────────────────────────
        // Scalar-element fixed arrays: use alloca + GEP.
        IrInstr::AllocArray {
            result,
            elem_ty,
            size,
            init,
        } => {
            if scalar_arrays.contains(result) {
                let ety_s = llvm_type_complete(elem_ty)?;
                emit_array_slot(out, result.0, elem_ty, *size)?;
                // Emit stores for initial values.
                for (i, iv) in init.iter().enumerate() {
                    let gep = format!("%ainit{}_{}", result.0, i);
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds [{} x {}], ptr %v{}, i64 0, i64 {}",
                        gep, size, ety_s, result.0, i
                    )?;
                    writeln!(
                        out,
                        "  store {} {}, ptr {}, align {}",
                        ety_s,
                        val(*iv),
                        gep,
                        ety_align(elem_ty)
                    )?;
                }
            } else {
                // Arrays of strings, records and other heap values are
                // runtime lists of boxed elements. The initial elements must
                // be pushed: `["a", "b"]` used to be an empty list natively,
                // so every load failed its bounds check.
                writeln!(out, "  %v{} = call ptr @iris_alloc_array()", result.0)?;
                for iv in init {
                    let boxed = box_to_ptr(
                        out,
                        func,
                        *iv,
                        &val(*iv),
                        func.value_type(*iv),
                        emitted_types.get(iv).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    writeln!(
                        out,
                        "  call void @iris_list_push(ptr %v{}, ptr {})",
                        result.0, boxed
                    )?;
                }
            }
        }

        IrInstr::ArrayCopy { result, array, ty } => match scalar_array_parts(ty) {
            Some((elem, len)) => emit_array_result(out, result.0, &val(*array), elem, len)?,
            None => {
                let n = *gep_counter;
                *gep_counter += 1;
                let src = val(*array);
                writeln!(out, "  %arrlen{n} = call i64 @iris_list_len(ptr {src})")?;
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_list_slice(ptr {src}, i64 0, i64 %arrlen{n})",
                    result.0
                )?;
            }
        },

        IrInstr::ArrayLoad {
            result,
            array,
            index,
            elem_ty,
        } => {
            if scalar_arrays.contains(array) {
                let ety_s = llvm_type_complete(elem_ty)?;
                let arr_size = find_alloc_size(func, *array);
                let gep = format!("%agep{}_{}", result.0, gep_counter);
                *gep_counter += 1;
                if let Some(sz) = arr_size {
                    let idx_val = val(*index);
                    writeln!(
                        out,
                        "  call void @__iris_chk_index(i64 {}, i64 {}, i64 {})",
                        idx_val, sz, instr_loc
                    )?;
                    writeln!(
                        out,
                        "  {} = getelementptr [{} x {}], ptr {}, i64 0, i64 {}",
                        gep,
                        sz,
                        ety_s,
                        val(*array),
                        val(*index)
                    )?;
                } else {
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds {}, ptr {}, i64 {}",
                        gep,
                        ety_s,
                        val(*array),
                        val(*index)
                    )?;
                }
                let range_suffix = if ety_s == "i64" {
                    if let Some(&bound) = bounded_scalar_arrays.get(array) {
                        let md_id = if let Some(&id) = range_md.get(&bound) {
                            id
                        } else {
                            let id = 90100 + range_md.len() as u32;
                            range_md.insert(bound, id);
                            id
                        };
                        format!(", !range !{md_id}")
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "  %v{} = load {}, ptr {}, align {}{}",
                    result.0,
                    ety_s,
                    gep,
                    ety_align(elem_ty),
                    range_suffix
                )?;
            } else {
                let raw = format!("%raw_arr{}", gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {} = call ptr @iris_array_load(ptr {}, i64 {})",
                    raw,
                    val(*array),
                    val(*index)
                )?;
                unbox_ptr_to_result(out, raw, result.0, elem_ty, gep_counter)?;
            }
        }

        IrInstr::ArrayStore {
            array,
            index,
            value,
        } => {
            if scalar_arrays.contains(array) {
                let vty = func.value_type(*value);
                let ety_s = vty
                    .and_then(|t| llvm_type_complete(t).ok())
                    .unwrap_or_else(|| "i64".to_owned());
                let arr_size = find_alloc_size(func, *array);
                let gep = format!("%asgep_{}", gep_counter);
                *gep_counter += 1;
                if let Some(sz) = arr_size {
                    let idx_val = val(*index);
                    writeln!(
                        out,
                        "  call void @__iris_chk_index(i64 {}, i64 {}, i64 {})",
                        idx_val, sz, instr_loc
                    )?;
                    writeln!(
                        out,
                        "  {} = getelementptr [{} x {}], ptr {}, i64 0, i64 {}",
                        gep,
                        sz,
                        ety_s,
                        val(*array),
                        val(*index)
                    )?;
                } else {
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds {}, ptr {}, i64 {}",
                        gep,
                        ety_s,
                        val(*array),
                        val(*index)
                    )?;
                }
                writeln!(out, "  store {} {}, ptr {}", ety_s, val(*value), gep)?;
            } else {
                let vv = val(*value);
                let vty = func.value_type(*value);
                let ptr_v = box_to_ptr(
                    out,
                    func,
                    *value,
                    &vv,
                    vty,
                    emitted_types.get(value).map(|s| s.as_str()),
                    gep_counter,
                )?;
                writeln!(
                    out,
                    "  call void @iris_array_store(ptr {}, i64 {}, ptr {})",
                    val(*array),
                    val(*index),
                    ptr_v
                )?;
            }
        }

        IrInstr::EnterBlock { .. }
        | IrInstr::ExitBlock { .. }
        | IrInstr::EnterScope { .. }
        | IrInstr::ExitScope { .. }
        | IrInstr::Drop { .. } => {
            // Structured block and drop-scope markers are metadata-only;
            // `DropElaborationPass` lowers `IrInstr::Drop` into `IrInstr::Call`
            // before codegen.
        }

        IrInstr::Borrow { result, place, .. } | IrInstr::Move { result, place } => {
            // Borrow/Move markers are normally resolved by CfgBorrowCheckerPass;
            // when they reach LLVM directly, emit an identity alias. `freeze` is an
            // exact identity for scalar/ptr/vector types and `select i1 true` works
            // for all first-class LLVM types including structs/tuples/arrays.
            let ty_s = emitted_types
                .get(place)
                .cloned()
                .or_else(|| {
                    func.value_type(*place)
                        .and_then(|t| llvm_type_complete(t).ok())
                })
                .ok_or_else(|| CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!("could not determine the type of borrow place %v{}", place.0),
                })?;
            if ty_s == "ptr"
                || ty_s == "double"
                || ty_s == "float"
                || ty_s.starts_with('i')
                || ty_s.starts_with("<")
            {
                writeln!(out, "  %v{} = freeze {} {}", result.0, ty_s, val(*place))?;
            } else {
                writeln!(
                    out,
                    "  %v{} = select i1 true, {} {}, {} {}",
                    result.0,
                    ty_s,
                    val(*place),
                    ty_s,
                    val(*place)
                )?;
            }
        }

        IrInstr::CellNew {
            result,
            init,
            elem_ty,
        } => {
            let ety_s = llvm_type_complete(elem_ty)?;
            let mut store_val = val(*init);
            let actual_ty = emitted_types.get(init).cloned().or_else(|| {
                func.value_type(*init)
                    .and_then(|t| llvm_type_complete(t).ok())
            });
            if let Some(actual) = actual_ty {
                store_val = coerce_llvm_store_val(out, &store_val, &actual, &ety_s, gep_counter)?;
            }
            if let Some(kind) = runtime_rc_kind_for_type(elem_ty) {
                *gep_counter += 1;
                let prev = format!("%cell_prev_{}", gep_counter);
                writeln!(out, "  {} = load ptr, ptr %v{}, align 8", prev, result.0)?;
                writeln!(
                    out,
                    "  call void @iris_retain_kind(ptr {}, i32 {})",
                    store_val, kind
                )?;
                writeln!(
                    out,
                    "  store ptr {}, ptr %v{}, align {}",
                    store_val,
                    result.0,
                    ety_align(elem_ty)
                )?;
                writeln!(
                    out,
                    "  call void @iris_release_kind(ptr {}, i32 {})",
                    prev, kind
                )?;
            } else {
                writeln!(
                    out,
                    "  store {} {}, ptr %v{}, align {}",
                    ety_s,
                    store_val,
                    result.0,
                    ety_align(elem_ty)
                )?;
            }
        }

        IrInstr::CellLoad {
            result,
            cell,
            result_ty,
        } => {
            let rty_s = llvm_type_complete(result_ty)?;
            writeln!(
                out,
                "  %v{} = load {}, ptr {}, align {}",
                result.0,
                rty_s,
                val(*cell),
                ety_align(result_ty)
            )?;
        }

        IrInstr::CellStore { cell, value } => {
            let inner_ty = match inferred_value_type(func, *cell, None) {
                Some(IrType::MutRef(inner)) => Some((*inner).clone()),
                _ => func.value_type(*value).cloned(),
            };
            let (slot_ty_s, align) = match &inner_ty {
                Some(t) => (llvm_type_complete(t)?, ety_align(t)),
                None => {
                    let s = emitted_types
                        .get(value)
                        .cloned()
                        .unwrap_or_else(|| "i64".to_owned());
                    let a = if s == "i1" { 1 } else { 8 };
                    (s, a)
                }
            };
            let mut store_val = val(*value);
            let actual_ty = emitted_types.get(value).cloned().or_else(|| {
                func.value_type(*value)
                    .and_then(|t| llvm_type_complete(t).ok())
            });
            if let Some(actual) = actual_ty {
                store_val =
                    coerce_llvm_store_val(out, &store_val, &actual, &slot_ty_s, gep_counter)?;
            }
            if let Some(kind) = inner_ty.as_ref().and_then(runtime_rc_kind_for_type) {
                *gep_counter += 1;
                let old = format!("%cell_old_{}", gep_counter);
                let cell_s = val(*cell);
                writeln!(out, "  {} = load ptr, ptr {}, align 8", old, cell_s)?;
                writeln!(
                    out,
                    "  call void @iris_retain_kind(ptr {}, i32 {})",
                    store_val, kind
                )?;
                writeln!(
                    out,
                    "  store ptr {}, ptr {}, align {}",
                    store_val, cell_s, align
                )?;
                writeln!(
                    out,
                    "  call void @iris_release_kind(ptr {}, i32 {})",
                    old, kind
                )?;
            } else {
                writeln!(
                    out,
                    "  store {} {}, ptr {}, align {}",
                    slot_ty_s,
                    store_val,
                    val(*cell),
                    align
                )?;
            }
        }

        // ── Memory / Tensor ops ────────────────────────────────────────────
        IrInstr::TensorOp {
            result, op, inputs, ..
        } => {
            match op {
                TensorOp::Einsum { notation } => {
                    // Dispatch known einsum patterns to C runtime functions.
                    // "mk,kn->mn" and similar 2-input contraction → matmul
                    if inputs.len() == 2 && is_matmul_notation(notation) {
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_matmul(ptr {}, ptr {})",
                            result.0,
                            val(inputs[0]),
                            val(inputs[1])
                        )?;
                    } else if inputs.len() == 2 {
                        let s_idx = str_table.get(notation.as_str()).copied().unwrap_or(0);
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_einsum(ptr @.str.{}, ptr {}, ptr {})",
                            result.0,
                            s_idx,
                            val(inputs[0]),
                            val(inputs[1])
                        )?;
                    } else if inputs.len() == 1 {
                        let s_idx = str_table.get(notation.as_str()).copied().unwrap_or(0);
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_einsum_single(ptr @.str.{}, ptr {})",
                            result.0,
                            s_idx,
                            val(inputs[0])
                        )?;
                    } else {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: format!(
                                "unsupported einsum notation '{}' with {} inputs",
                                notation,
                                inputs.len()
                            ),
                        });
                    }
                }
                TensorOp::Unary { op: unary_op } => {
                    if inputs.len() == 1 {
                        let fn_name = match unary_op.as_str() {
                            "relu" => "iris_tensor_relu",
                            "sigmoid" => "iris_tensor_sigmoid",
                            "tanh" => "iris_tensor_tanh_act",
                            "neg" => "iris_tensor_neg",
                            "exp" => "iris_tensor_exp",
                            "log" => "iris_tensor_log",
                            "sqrt" => "iris_tensor_sqrt",
                            "abs" => "iris_tensor_abs",
                            _ => {
                                return Err(CodegenError::Unsupported {
                                    backend: "llvm".into(),
                                    detail: format!("unsupported tensor unary op '{}'", unary_op),
                                });
                            }
                        };
                        writeln!(
                            out,
                            "  %v{} = call ptr @{}(ptr {})",
                            result.0,
                            fn_name,
                            val(inputs[0])
                        )?;
                    } else {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: "tensor unary op requires exactly 1 input".into(),
                        });
                    }
                }
                TensorOp::Reshape => {
                    // Reshape: first input is tensor, remaining are dimension i64s.
                    // For now, generate a call to iris_tensor_reshape with ndim + dims.
                    if inputs.len() >= 2 {
                        let ndim = inputs.len() - 1;
                        // Build shape array on the stack
                        let shape_arr = format!("%reshape_shape_{}", result.0);
                        writeln!(out, "  {} = alloca i64, i32 {}", shape_arr, ndim)?;
                        for (i, dim_val) in inputs[1..].iter().enumerate() {
                            let gep = format!("%reshape_gep_{}_{}", result.0, i);
                            writeln!(
                                out,
                                "  {} = getelementptr i64, ptr {}, i32 {}",
                                gep, shape_arr, i
                            )?;
                            writeln!(out, "  store i64 {}, ptr {}", val(*dim_val), gep)?;
                        }
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_reshape(ptr {}, i32 {}, ptr {})",
                            result.0,
                            val(inputs[0]),
                            ndim,
                            shape_arr
                        )?;
                    } else {
                        // Single input: flatten (reshape to 1D)
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_reshape(ptr {}, i32 0, ptr null)",
                            result.0,
                            val(inputs[0])
                        )?;
                    }
                }
                TensorOp::Transpose { axes } => {
                    if inputs.len() == 1 {
                        if axes.is_empty() {
                            // Default reverse transpose
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_tensor_transpose(ptr {}, i32 0, ptr null)",
                                result.0,
                                val(inputs[0])
                            )?;
                        } else {
                            let ndim = axes.len();
                            let axes_arr = format!("%trans_axes_{}", result.0);
                            writeln!(out, "  {} = alloca i32, i32 {}", axes_arr, ndim)?;
                            for (i, &ax) in axes.iter().enumerate() {
                                let gep = format!("%trans_gep_{}_{}", result.0, i);
                                writeln!(
                                    out,
                                    "  {} = getelementptr i32, ptr {}, i32 {}",
                                    gep, axes_arr, i
                                )?;
                                writeln!(out, "  store i32 {}, ptr {}", ax, gep)?;
                            }
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_tensor_transpose(ptr {}, i32 {}, ptr {})",
                                result.0,
                                val(inputs[0]),
                                ndim,
                                axes_arr
                            )?;
                        }
                    } else {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: "tensor transpose requires exactly 1 input".into(),
                        });
                    }
                }
                TensorOp::Reduce {
                    op: reduce_op,
                    axes,
                    keepdims,
                } => {
                    if inputs.len() == 1 && axes.len() == 1 {
                        let fn_name = match reduce_op.as_str() {
                            "sum" => "iris_tensor_reduce_sum",
                            "max" => "iris_tensor_reduce_max",
                            "mean" => "iris_tensor_reduce_mean",
                            _ => {
                                return Err(CodegenError::Unsupported {
                                    backend: "llvm".into(),
                                    detail: format!("unsupported tensor reduce op '{}'", reduce_op),
                                });
                            }
                        };
                        writeln!(
                            out,
                            "  %v{} = call ptr @{}(ptr {}, i32 {}, i32 {})",
                            result.0,
                            fn_name,
                            val(inputs[0]),
                            axes[0] as i32,
                            if *keepdims { 1 } else { 0 }
                        )?;
                    } else if inputs.len() == 1 {
                        let s_idx = str_table.get(reduce_op.as_str()).copied().unwrap_or(0);
                        let num_axes = axes.len();
                        let axes_arr = if num_axes > 0 {
                            let arr_name = format!("%reduce_axes_{}", result.0);
                            writeln!(out, "  {} = alloca i32, i32 {}", arr_name, num_axes)?;
                            for (i, &axis) in axes.iter().enumerate() {
                                let ptr_reg = format!("%axes_ptr_{}_{}", result.0, i);
                                writeln!(
                                    out,
                                    "  {} = getelementptr inbounds i32, ptr {}, i32 {}",
                                    ptr_reg, arr_name, i
                                )?;
                                writeln!(out, "  store i32 {}, ptr {}", axis as i32, ptr_reg)?;
                            }
                            arr_name
                        } else {
                            "null".to_owned()
                        };
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_tensor_reduce_multi(ptr {}, ptr @.str.{}, i32 {}, ptr {}, i32 {})",
                            result.0,
                            val(inputs[0]),
                            s_idx,
                            num_axes as i32,
                            axes_arr,
                            if *keepdims { 1 } else { 0 }
                        )?;
                    } else {
                        return Err(CodegenError::Unsupported {
                            backend: "llvm".into(),
                            detail: format!("tensor reduce requires 1 input, got {}", inputs.len()),
                        });
                    }
                }
            }
        }

        // A tensor is the runtime's `IrisTensor*`, whose `f32` data and shape
        // it owns: an index is resolved, and checked, by the runtime.
        IrInstr::Load {
            result,
            tensor,
            indices,
            result_ty,
        } => {
            let idx = tensor_index_args(out, func, &val, indices, gep_counter)?;
            let tv = val(*tensor);
            let call = format!("call double (ptr, i32, ...) @iris_tensor_get_at(ptr {tv}, {idx})");
            match result_ty {
                IrType::Scalar(DType::F64) => writeln!(out, "  %v{} = {call}", result.0)?,
                IrType::Scalar(d) => {
                    let raw = format!("%tget{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(out, "  {raw} = {call}")?;
                    let ty_s = llvm_type_complete(result_ty)?;
                    let conv = match d {
                        DType::F32 => "fptrunc",
                        DType::Bool | DType::U8 | DType::U32 | DType::U64 | DType::USize => {
                            "fptoui"
                        }
                        _ => "fptosi",
                    };
                    writeln!(out, "  %v{} = {conv} double {raw} to {ty_s}", result.0)?;
                }
                other => {
                    return Err(CodegenError::Unsupported {
                        backend: "llvm".into(),
                        detail: format!("a tensor element read as `{other}`"),
                    })
                }
            }
        }

        IrInstr::Store {
            tensor,
            indices,
            value,
        } => {
            let idx = tensor_index_args(out, func, &val, indices, gep_counter)?;
            let vty = func
                .value_type(*value)
                .cloned()
                .unwrap_or(IrType::Scalar(DType::F64));
            let v = match &vty {
                IrType::Scalar(DType::F64) => val(*value),
                IrType::Scalar(d) => {
                    let wide = format!("%tset{}", gep_counter);
                    *gep_counter += 1;
                    let from = llvm_type_complete(&vty)?;
                    let conv = match d {
                        DType::F32 => "fpext",
                        DType::Bool | DType::U8 | DType::U32 | DType::U64 | DType::USize => {
                            "uitofp"
                        }
                        _ => "sitofp",
                    };
                    writeln!(out, "  {wide} = {conv} {from} {} to double", val(*value))?;
                    wide
                }
                other => {
                    return Err(CodegenError::Unsupported {
                        backend: "llvm".into(),
                        detail: format!("storing a `{other}` into a tensor"),
                    })
                }
            };
            writeln!(
                out,
                "  call void (ptr, double, i32, ...) @iris_tensor_set_at(ptr {}, double {v}, {idx})",
                val(*tensor)
            )?;
        }

        // ── Concurrency ───────────────────────────────────────────────────
        IrInstr::ParFor {
            body_fn,
            start,
            end,
            args,
            ..
        } => {
            // The lowerer lambda-lifts the body to
            //   __par_body_N(loop_var, capture0, capture1, ...)
            // but the runtime can only call it as `fn(int64_t i, void* env)`.
            // The captures in `args` were previously ignored here, so every
            // capture parameter received an uninitialised register — a garbage
            // pointer that segfaulted the moment the body touched it (an
            // `atomic_add` inside a `par for` was the reported case). A body
            // with no captures happened to work, which is why this survived.
            //
            // Fix: pack the captures into a closure environment with the same
            // helper closures already use, and pass it as the runtime's `arg`.
            // `emit_function_ir_with_name` gives `__par_body_*` the matching
            // `(i64 %var, ptr %env)` signature and unpacks them on entry.
            // See docs/known-issues.md issue 12.
            let mut cap_args = vec![];
            for c in args {
                let cv = val(*c);
                let cty = func.value_type(*c);
                let ptr_c = box_to_ptr(
                    out,
                    func,
                    *c,
                    &cv,
                    cty,
                    emitted_types.get(c).map(|s| s.as_str()),
                    gep_counter,
                )?;
                cap_args.push(format!("ptr {}", ptr_c));
            }

            let env = if args.is_empty() {
                "null".to_owned()
            } else {
                *gep_counter += 1;
                let env_name = format!("%par_env{}", gep_counter);
                let mut mk_args = vec![format!("ptr @{}", body_fn), format!("i32 {}", args.len())];
                mk_args.extend(cap_args);
                writeln!(
                    out,
                    "  {} = call ptr (ptr, i32, ...) @iris_make_closure({})",
                    env_name,
                    mk_args.join(", ")
                )?;
                env_name
            };

            writeln!(
                out,
                "  call void @iris_par_for(ptr @{}, i64 {}, i64 {}, ptr {})",
                body_fn,
                val(*start),
                val(*end),
                env
            )?;
            // iris_par_for joins its workers before returning, including for
            // empty ranges. The caller owns the temporary capture environment.
            if !args.is_empty() {
                writeln!(out, "  call void @iris_drop_box(ptr {})", env)?;
            }
        }

        IrInstr::ChanNew {
            result, capacity, ..
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_chan_new(i64 {})",
                result.0,
                val(*capacity)
            )?;
        }
        IrInstr::ChanSend { chan, value } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  call void @iris_chan_send(ptr {}, ptr {})",
                val(*chan),
                ptr_v
            )?;
        }
        IrInstr::ChanRecv {
            result,
            chan,
            elem_ty,
        } => {
            // iris_chan_recv returns IrisVal* (boxed); unbox to the element type and free the box.
            let raw = format!("%raw_recv{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_chan_recv(ptr {})",
                raw,
                val(*chan)
            )?;
            match elem_ty {
                IrType::Scalar(DType::I64) | IrType::Scalar(DType::U64) => {
                    writeln!(
                        out,
                        "  %v{} = call i64 @iris_unbox_i64(ptr {})",
                        result.0, raw
                    )?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
                IrType::Scalar(DType::I32) | IrType::Scalar(DType::U32) => {
                    let tmp = format!("%raw_recv_i64_{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(out, "  {} = call i64 @iris_unbox_i64(ptr {})", tmp, raw)?;
                    writeln!(out, "  %v{} = trunc i64 {} to i32", result.0, tmp)?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
                IrType::Scalar(DType::F64) => {
                    writeln!(
                        out,
                        "  %v{} = call double @iris_unbox_f64(ptr {})",
                        result.0, raw
                    )?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
                IrType::Scalar(DType::F32) => {
                    let tmp = format!("%raw_recv_f64_{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(out, "  {} = call double @iris_unbox_f64(ptr {})", tmp, raw)?;
                    writeln!(out, "  %v{} = fptrunc double {} to float", result.0, tmp)?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
                IrType::Scalar(DType::Bool) => {
                    let tmp = format!("%raw_recv_bool_{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(out, "  {} = call i32 @iris_unbox_bool(ptr {})", tmp, raw)?;
                    writeln!(out, "  %v{} = trunc i32 {} to i1", result.0, tmp)?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
                _ if runtime_rc_kind_for_type(elem_ty).is_some() => {
                    let kind = runtime_rc_kind_for_type(elem_ty).unwrap();
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_unbox_pop_ptr(ptr {}, i32 {})",
                        result.0, raw, kind
                    )?;
                }
                _ => {
                    unbox_ptr_to_result(out, raw.clone(), result.0, elem_ty, gep_counter)?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", raw)?;
                }
            }
        }
        IrInstr::Spawn { body_fn, args } => {
            let tramp_name = format!("{}_trampoline", body_fn);
            if args.is_empty() {
                writeln!(
                    out,
                    "  call void @iris_spawn_fn(ptr @{}, ptr null)",
                    tramp_name
                )?;
            } else {
                let pool_save = format!("%spawn_pool{}", gep_counter);
                let arg_buf = format!("%spawn_args{}", gep_counter);
                *gep_counter += 1;
                let alloc_size = (args.len() as i64) * 8;
                writeln!(out, "  {} = call i64 @iris_async_pause_pool()", pool_save)?;
                writeln!(out, "  call void @iris_set_alloc_site(i64 {instr_loc})")?;
                writeln!(
                    out,
                    "  {} = call ptr @iris_alloc_bytes(i64 {})",
                    arg_buf, alloc_size
                )?;
                for (i, arg_id) in args.iter().enumerate() {
                    let slot = format!("%spawn_arg_slot{}_{}", gep_counter, i);
                    writeln!(
                        out,
                        "  {} = getelementptr ptr, ptr {}, i64 {}",
                        slot, arg_buf, i
                    )?;
                    let arg_val = val(*arg_id);
                    let (boxed, did_alloc) = box_to_ptr_tracked(
                        out,
                        func,
                        *arg_id,
                        &arg_val,
                        func.value_type(*arg_id),
                        emitted_types.get(arg_id).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    if !did_alloc {
                        writeln!(out, "  call void @iris_retain(ptr {})", boxed)?;
                    }
                    writeln!(out, "  store ptr {}, ptr {}", boxed, slot)?;
                }
                writeln!(
                    out,
                    "  call void @iris_spawn_fn(ptr @{}, ptr {})",
                    tramp_name, arg_buf
                )?;
                writeln!(
                    out,
                    "  call void @iris_async_resume_pool(i64 {})",
                    pool_save
                )?;
            }
        }

        // ── Atomics ───────────────────────────────────────────────────────
        IrInstr::AtomicNew { result, value, .. }
            if is_atomic_i64(func, *result) && is_plain_i64(func, *value, emitted_types) =>
        {
            writeln!(
                out,
                "  %v{} = call ptr @iris_atomic_new_i64(i64 {})",
                result.0,
                val(*value)
            )?;
        }
        IrInstr::AtomicNew { result, value, .. } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_atomic_new(ptr {})",
                result.0, ptr_v
            )?;
        }
        IrInstr::AtomicLoad {
            result,
            atomic,
            result_ty: IrType::Scalar(DType::I64),
        } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_atomic_load_i64(ptr {})",
                result.0,
                val(*atomic)
            )?;
        }
        IrInstr::AtomicLoad {
            result,
            atomic,
            result_ty,
        } => {
            let tmp = format!("%raw_atomic{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_atomic_load(ptr {})",
                tmp,
                val(*atomic)
            )?;
            // The snapshot is owned, even if a writer replaces the value
            // between the load and the unbox.
            if let Some(kind) = runtime_rc_kind_for_type(result_ty) {
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_unbox_pop_ptr(ptr {}, i32 {})",
                    result.0, tmp, kind
                )?;
            } else {
                unbox_ptr_to_result(out, tmp.clone(), result.0, result_ty, gep_counter)?;
                writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
            }
        }
        IrInstr::AtomicStore { atomic, value }
            if is_atomic_i64(func, *atomic) && is_plain_i64(func, *value, emitted_types) =>
        {
            writeln!(
                out,
                "  call void @iris_atomic_store_i64(ptr {}, i64 {})",
                val(*atomic),
                val(*value)
            )?;
        }
        IrInstr::AtomicStore { atomic, value } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  call void @iris_atomic_store(ptr {}, ptr {})",
                val(*atomic),
                ptr_v
            )?;
        }
        IrInstr::AtomicAdd {
            result,
            atomic,
            value,
            result_ty: IrType::Scalar(DType::I64),
        } if is_plain_i64(func, *value, emitted_types) => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_atomic_add_i64(ptr {}, i64 {})",
                result.0,
                val(*atomic),
                val(*value)
            )?;
        }
        IrInstr::AtomicAdd {
            result,
            atomic,
            value,
            result_ty,
        } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let (ptr_v, temporary) = box_to_ptr_tracked(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            let tmp = format!("%raw_atomic_add{}", gep_counter);
            *gep_counter += 1;
            // A box of a narrow or an unsigned number does not say its type.
            let kind = IntKind::of(result_ty).filter(|k| !matches!(k.name, "i32" | "i64"));
            let (helper, kind) = match kind {
                Some(k) => ("iris_atomic_add_int", format!(", i32 {}", k.code)),
                None => ("iris_atomic_add", String::new()),
            };
            writeln!(
                out,
                "  {} = call ptr @{helper}(ptr {}, ptr {}{kind})",
                tmp,
                val(*atomic),
                ptr_v
            )?;
            unbox_ptr_to_result(out, tmp.clone(), result.0, result_ty, gep_counter)?;
            writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
            if temporary {
                writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_v)?;
            }
        }
        IrInstr::MutexNew { result, value, .. } => {
            let initial = box_to_ptr(
                out,
                func,
                *value,
                &val(*value),
                func.value_type(*value),
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_mutex_new(ptr {})",
                result.0, initial
            )?;
        }
        IrInstr::MutexLock {
            result,
            mutex,
            result_ty,
        } => {
            let tmp = format!("%raw_mutex{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_mutex_lock(ptr {})",
                tmp,
                val(*mutex)
            )?;
            unbox_ptr_to_result(out, tmp, result.0, result_ty, gep_counter)?;
        }
        IrInstr::MutexUnlock { mutex } => {
            writeln!(out, "  call void @iris_mutex_unlock(ptr {})", val(*mutex))?;
        }

        // ── Option / Result ────────────────────────────────────────────────
        IrInstr::MakeSome { result, value, .. } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_make_some(ptr {})",
                result.0, ptr_v
            )?;
        }
        IrInstr::MakeNone { result, .. } => {
            writeln!(out, "  %v{} = call ptr @iris_make_none()", result.0)?;
        }
        IrInstr::IsSome { result, operand } => {
            if unboxed_map_gets.contains(operand) {
                writeln!(
                    out,
                    "  %v{} = select i1 {}, i1 true, i1 false",
                    result.0,
                    val(*operand)
                )?;
            } else {
                writeln!(
                    out,
                    "  %v{}_raw = call i32 @iris_is_some(ptr {})",
                    result.0,
                    val(*operand)
                )?;
                writeln!(out, "  %v{} = trunc i32 %v{}_raw to i1", result.0, result.0)?;
            }
        }
        IrInstr::OptionUnwrap {
            result,
            operand,
            result_ty,
            ..
        } => {
            if unboxed_map_gets.contains(operand) {
                writeln!(
                    out,
                    "  %v{} = call i64 @__iris_unbox_opt_i64(i1 {}, ptr %mval_{}, i64 {})",
                    result.0,
                    val(*operand),
                    operand.0,
                    instr_loc
                )?;
            } else {
                // If the operand was already eagerly unboxed (e.g. by MapGet/ListGet),
                // emitted_types will show a scalar type rather than "ptr" — just copy it.
                let operand_emitted = emitted_types
                    .get(operand)
                    .map(|s| s.as_str())
                    .unwrap_or("ptr");
                if operand_emitted != "ptr" {
                    // Already unboxed — copy the scalar value directly.
                    let expected_ty = llvm_type_complete(result_ty)?;
                    if operand_emitted == expected_ty {
                        writeln!(
                            out,
                            "  %v{} = add {} {}, 0",
                            result.0,
                            expected_ty,
                            val(*operand)
                        )?;
                    } else {
                        writeln!(
                            out,
                            "  %v{} = bitcast {} {} to {}",
                            result.0,
                            operand_emitted,
                            val(*operand),
                            expected_ty
                        )?;
                    }
                    let _ = expected_ty; // type already in emitted_types from sub-pass D
                } else {
                    let tmp = format!("%raw_ouw{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(
                        out,
                        "  {} = call ptr @iris_option_unwrap(ptr {})",
                        tmp,
                        val(*operand)
                    )?;
                    unbox_ptr_to_result(out, tmp, result.0, result_ty, gep_counter)?;
                }
            }
        }
        IrInstr::MakeOk { result, value, .. } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_make_ok(ptr {})",
                result.0, ptr_v
            )?;
        }
        IrInstr::MakeErr { result, value, .. } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let ptr_v = box_to_ptr(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_make_err(ptr {})",
                result.0, ptr_v
            )?;
        }
        IrInstr::IsOk { result, operand } => {
            writeln!(
                out,
                "  %v{}_raw = call i32 @iris_is_ok(ptr {})",
                result.0,
                val(*operand)
            )?;
            writeln!(out, "  %v{} = trunc i32 %v{}_raw to i1", result.0, result.0)?;
        }
        IrInstr::ResultUnwrap {
            result,
            operand,
            result_ty,
            ..
        } => {
            let tmp = format!("%raw_ruw{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_result_unwrap(ptr {})",
                tmp,
                val(*operand)
            )?;
            unbox_ptr_to_result(out, tmp, result.0, result_ty, gep_counter)?;
        }
        IrInstr::ResultUnwrapErr {
            result,
            operand,
            result_ty,
            ..
        } => {
            let tmp = format!("%raw_rwe{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_result_unwrap_err(ptr {})",
                tmp,
                val(*operand)
            )?;
            unbox_ptr_to_result(out, tmp, result.0, result_ty, gep_counter)?;
        }

        // ── Strings ───────────────────────────────────────────────────────
        IrInstr::ConstStr { result, value } => {
            if let Some(&idx) = str_table.get(value) {
                let len = value.len() + 1;
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_intern_lit(ptr @.str.cache.{}, ptr @.str.{}, i64 {})",
                    result.0, idx, idx, len
                )?;
            } else {
                writeln!(out, "  %v{} = call ptr @iris_const_str()", result.0)?;
            }
        }
        IrInstr::StrLen { result, operand } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_str_len(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::StrConcat { result, lhs, rhs } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_concat(ptr {}, ptr {})",
                result.0,
                val(*lhs),
                val(*rhs)
            )?;
        }
        IrInstr::StrContains {
            result,
            haystack,
            needle,
        } => {
            writeln!(
                out,
                "  %v{} = call i1 @iris_str_contains(ptr {}, ptr {})",
                result.0,
                val(*haystack),
                val(*needle)
            )?;
        }
        IrInstr::StrStartsWith {
            result,
            haystack,
            prefix,
        } => {
            writeln!(
                out,
                "  %v{} = call i1 @iris_str_starts_with(ptr {}, ptr {})",
                result.0,
                val(*haystack),
                val(*prefix)
            )?;
        }
        IrInstr::StrEndsWith {
            result,
            haystack,
            suffix,
        } => {
            writeln!(
                out,
                "  %v{} = call i1 @iris_str_ends_with(ptr {}, ptr {})",
                result.0,
                val(*haystack),
                val(*suffix)
            )?;
        }
        IrInstr::StrToUpper { result, operand } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_to_upper(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::StrToLower { result, operand } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_to_lower(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::StrTrim { result, operand } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_trim(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::StrRepeat {
            result,
            operand,
            count,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_repeat(ptr {}, i64 {})",
                result.0,
                val(*operand),
                val(*count)
            )?;
        }
        IrInstr::StrIndex {
            result,
            string,
            index,
        } => {
            let idx_v =
                coerce_to_type(*index, "i64", consts, func, emitted_types, gep_counter, out)?;
            writeln!(
                out,
                "  %v{} = call i64 @iris_str_index(ptr {}, i64 {})",
                result.0,
                val(*string),
                idx_v
            )?;
        }
        IrInstr::StrSlice {
            result,
            string,
            start,
            end,
        } => {
            let start_v =
                coerce_to_type(*start, "i64", consts, func, emitted_types, gep_counter, out)?;
            let end_v = coerce_to_type(*end, "i64", consts, func, emitted_types, gep_counter, out)?;
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_slice(ptr {}, i64 {}, i64 {})",
                result.0,
                val(*string),
                start_v,
                end_v
            )?;
        }
        IrInstr::StrFind {
            result,
            haystack,
            needle,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_find(ptr {}, ptr {})",
                result.0,
                val(*haystack),
                val(*needle)
            )?;
        }
        IrInstr::StrReplace {
            result,
            string,
            from,
            to,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_replace(ptr {}, ptr {}, ptr {})",
                result.0,
                val(*string),
                val(*from),
                val(*to)
            )?;
        }

        // ── Collections ────────────────────────────────────────────────────
        IrInstr::ListNew { result, .. } => {
            writeln!(out, "  %v{} = call ptr @iris_list_new()", result.0)?;
            let nn = format!("%lnn_{}", gep_counter);
            *gep_counter += 1;
            writeln!(out, "  {nn} = icmp ne ptr %v{}, null", result.0)?;
            writeln!(out, "  call void @llvm.assume(i1 {nn})")?;
        }
        IrInstr::ListPush { list, value } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let inferred = inferred_value_type(func, *value, vty);
            let lv = coerce_to_type(*list, "ptr", consts, func, emitted_types, gep_counter, out)?;
            // DWARF describes IrisList.data as an array of boxed IrisVal pointers.
            let debug = EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get);
            match inferred.as_ref() {
                Some(IrType::Scalar(DType::I64)) if !debug => {
                    writeln!(
                        out,
                        "  call void @__iris_list_push_i64_fast(ptr {}, i64 {})",
                        lv, vv
                    )?;
                }
                Some(IrType::Scalar(DType::F64)) if !debug => {
                    writeln!(
                        out,
                        "  call void @__iris_list_push_f64_fast(ptr {}, double {})",
                        lv, vv
                    )?;
                }
                Some(IrType::Scalar(DType::U8)) if !debug => {
                    writeln!(
                        out,
                        "  call void @__iris_list_push_u8_fast(ptr {}, i8 {})",
                        lv, vv
                    )?;
                }
                _ => {
                    let ptr_v = box_to_ptr(
                        out,
                        func,
                        *value,
                        &vv,
                        vty,
                        emitted_types.get(value).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    writeln!(
                        out,
                        "  call void @iris_list_push(ptr {}, ptr {})",
                        lv, ptr_v
                    )?;
                }
            }
        }
        IrInstr::ListLen { result, list } => {
            if raw_list_ctx.is_some_and(|ctx| *list == ctx.list_vid) {
                writeln!(out, "  %v{} = add i64 %__raw_len, 0", result.0)?;
            } else {
                // Coerce the operand: a list whose element type never resolved can
                // reach here emitted as `i64`, and `iris_list_len(ptr)` then gets an
                // integer -- invalid IR. Same shape as the `GetVariantTag` fix.
                // See known-issues #55.
                let lv =
                    coerce_to_type(*list, "ptr", consts, func, emitted_types, gep_counter, out)?;
                writeln!(
                    out,
                    "  %v{} = call i64 @__iris_list_len_fast(ptr {})",
                    result.0, lv
                )?;
            }
        }
        IrInstr::ListGet {
            result,
            list,
            index,
            elem_ty,
        } => {
            let resolved_elem_ty = elem_ty.clone();

            let idx_v =
                coerce_to_type(*index, "i64", consts, func, emitted_types, gep_counter, out)?;
            if let Some(ctx) = raw_list_ctx.filter(|ctx| *list == ctx.list_vid) {
                writeln!(
                    out,
                    "  call void @__iris_chk_index(i64 {}, i64 %__raw_len, i64 {})",
                    idx_v, instr_loc
                )?;
                let ety = ctx.elem_kind.llvm_elem_ty();
                let align = elem_align(ety);
                let gp = format!("%rlgp_{}", *gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {gp} = getelementptr inbounds {ety}, ptr %__raw_data, i64 {idx_v}"
                )?;
                writeln!(
                    out,
                    "  %v{} = load {ety}, ptr {gp}, align {align}, !tbaa !90005",
                    result.0
                )?;
            } else {
                // Inline direct memory access for scalars, or fallback to generic unbox.
                match &resolved_elem_ty {
                    IrType::Scalar(DType::I64) => {
                        let lv = coerce_to_type(
                            *list,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                            out,
                            "  %v{} = call i64 @__iris_list_get_i64_fast(ptr {}, i64 {}, i64 {})",
                            result.0, lv, idx_v, instr_loc
                        )?;
                    }
                    IrType::Scalar(DType::U8) => {
                        let lv = coerce_to_type(
                            *list,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                            out,
                            "  %v{} = call i8 @__iris_list_get_u8_fast(ptr {}, i64 {}, i64 {})",
                            result.0, lv, idx_v, instr_loc
                        )?;
                    }
                    IrType::Scalar(DType::I32) => {
                        let tmp = format!("%raw_get{}", gep_counter);
                        *gep_counter += 1;
                        let tmp2 = format!("%raw_i64_{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_list_get(ptr {}, i64 {})",
                            tmp,
                            val(*list),
                            idx_v
                        )?;
                        writeln!(out, "  {} = call i64 @iris_unbox_i64(ptr {})", tmp2, tmp)?;
                        writeln!(out, "  %v{} = trunc i64 {} to i32", result.0, tmp2)?;
                    }
                    IrType::Scalar(DType::F64) => {
                        let lv = coerce_to_type(
                            *list,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                        out,
                        "  %v{} = call double @__iris_list_get_f64_fast(ptr {}, i64 {}, i64 {})",
                        result.0, lv, idx_v, instr_loc
                    )?;
                    }
                    IrType::Scalar(DType::F32) => {
                        let tmp = format!("%raw_get{}", gep_counter);
                        *gep_counter += 1;
                        let tmp2 = format!("%raw_f64_{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_list_get(ptr {}, i64 {})",
                            tmp,
                            val(*list),
                            idx_v
                        )?;
                        writeln!(out, "  {} = call double @iris_unbox_f64(ptr {})", tmp2, tmp)?;
                        writeln!(out, "  %v{} = fptrunc double {} to float", result.0, tmp2)?;
                    }
                    IrType::Scalar(DType::Bool) => {
                        let tmp = format!("%raw_get{}", gep_counter);
                        *gep_counter += 1;
                        let tmp2 = format!("%raw_bool{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_list_get(ptr {}, i64 {})",
                            tmp,
                            val(*list),
                            idx_v
                        )?;
                        writeln!(out, "  {} = call i32 @iris_unbox_bool(ptr {})", tmp2, tmp)?;
                        writeln!(out, "  %v{} = trunc i32 {} to i1", result.0, tmp2)?;
                    }
                    IrType::Str => {
                        let tmp = format!("%raw_get{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_list_get(ptr {}, i64 {})",
                            tmp,
                            val(*list),
                            idx_v
                        )?;
                        writeln!(
                            out,
                            "  %v{} = call ptr @iris_unbox_str(ptr {})",
                            result.0, tmp
                        )?;
                    }
                    _ => {
                        let tmp = format!("%raw_get{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(
                            out,
                            "  {} = call ptr @iris_list_get(ptr {}, i64 {})",
                            tmp,
                            val(*list),
                            idx_v
                        )?;
                        match &resolved_elem_ty {
                            IrType::Array { elem, len } if is_scalar_type(elem) => {
                                // Copy before RC can release the list and free its box.
                                let ty = llvm_type_complete(elem)?;
                                let id = result.0;
                                writeln!(out, "  %arr_src{id} = call ptr @iris_unbox_native_object(ptr {tmp})")?;
                                writeln!(out, "  %arr_val{id} = load [{len} x {ty}], ptr %arr_src{id}, align 1")?;
                                writeln!(
                                    out,
                                    "  store [{len} x {ty}] %arr_val{id}, ptr %v{id}, align 16"
                                )?;
                            }
                            _ => unbox_ptr_to_result(
                                out,
                                tmp,
                                result.0,
                                &resolved_elem_ty,
                                gep_counter,
                            )?,
                        }
                    }
                }
            }
        }
        IrInstr::ListSet { list, index, value } => {
            let idx_v =
                coerce_to_type(*index, "i64", consts, func, emitted_types, gep_counter, out)?;
            if let Some(ctx) = raw_list_ctx.filter(|ctx| *list == ctx.list_vid) {
                let ety = ctx.elem_kind.llvm_elem_ty();
                let align = elem_align(ety);
                let val_v =
                    coerce_to_type(*value, ety, consts, func, emitted_types, gep_counter, out)?;
                writeln!(
                    out,
                    "  call void @__iris_chk_index(i64 {}, i64 %__raw_len, i64 {})",
                    idx_v, instr_loc
                )?;
                let gp = format!("%rlsp_{}", *gep_counter);
                *gep_counter += 1;
                writeln!(
                    out,
                    "  {gp} = getelementptr inbounds {ety}, ptr %__raw_data, i64 {idx_v}"
                )?;
                writeln!(
                    out,
                    "  store {ety} {val_v}, ptr {gp}, align {align}, !tbaa !90005"
                )?;
            } else {
                let vv = val(*value);
                let vty = func.value_type(*value);
                let inferred = match func.value_type(*list) {
                    Some(IrType::List(inner)) => Some((**inner).clone()),
                    _ => inferred_value_type(func, *value, vty),
                };
                let lv =
                    coerce_to_type(*list, "ptr", consts, func, emitted_types, gep_counter, out)?;

                match inferred.as_ref() {
                    Some(IrType::Scalar(DType::I64)) => {
                        let iv = coerce_to_type(
                            *value,
                            "i64",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                            out,
                            "  call void @__iris_list_set_i64_fast(ptr {}, i64 {}, i64 {}, i64 {})",
                            lv, idx_v, iv, instr_loc
                        )?;
                    }
                    Some(IrType::Scalar(DType::F64)) => {
                        let fv = coerce_to_type(
                            *value,
                            "double",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                        out,
                        "  call void @__iris_list_set_f64_fast(ptr {}, i64 {}, double {}, i64 {})",
                        lv, idx_v, fv, instr_loc
                    )?;
                    }
                    Some(IrType::Scalar(DType::U8)) => {
                        let bv = coerce_to_type(
                            *value,
                            "i8",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                            out,
                            "  call void @__iris_list_set_u8_fast(ptr {}, i64 {}, i8 {}, i64 {})",
                            lv, idx_v, bv, instr_loc
                        )?;
                    }
                    _ => {
                        let ptr_v = box_to_ptr(
                            out,
                            func,
                            *value,
                            &vv,
                            vty,
                            emitted_types.get(value).map(|s| s.as_str()),
                            gep_counter,
                        )?;
                        writeln!(
                            out,
                            "  call void @iris_list_set(ptr {}, i64 {}, ptr {})",
                            lv, idx_v, ptr_v
                        )?;
                    }
                }
            }
        }
        IrInstr::ListPop {
            result,
            list,
            elem_ty,
        } => {
            let resolved_elem_ty = elem_ty.clone();
            let tmp = format!("%raw_pop{}", gep_counter);
            *gep_counter += 1;
            writeln!(
                out,
                "  {} = call ptr @iris_list_pop(ptr {})",
                tmp,
                val(*list)
            )?;

            // iris_list_pop returns IrisVal* (boxed); unbox and release the wrapper box.
            match &resolved_elem_ty {
                IrType::Scalar(DType::I64) => {
                    writeln!(
                        out,
                        "  %v{} = call i64 @iris_unbox_i64(ptr {})",
                        result.0, tmp
                    )?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
                }
                IrType::Scalar(DType::F64) => {
                    writeln!(
                        out,
                        "  %v{} = call double @iris_unbox_f64(ptr {})",
                        result.0, tmp
                    )?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
                }
                IrType::Scalar(DType::Bool) => {
                    let tmp2 = format!("%raw_popbool{}", gep_counter);
                    *gep_counter += 1;
                    writeln!(out, "  {} = call i32 @iris_unbox_bool(ptr {})", tmp2, tmp)?;
                    writeln!(out, "  %v{} = trunc i32 {} to i1", result.0, tmp2)?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
                }
                _ if runtime_rc_kind_for_type(&resolved_elem_ty).is_some() => {
                    let kind = runtime_rc_kind_for_type(&resolved_elem_ty).unwrap();
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_unbox_pop_ptr(ptr {}, i32 {})",
                        result.0, tmp, kind
                    )?;
                }
                _ => {
                    unbox_ptr_to_result(
                        out,
                        tmp.clone(),
                        result.0,
                        &resolved_elem_ty,
                        gep_counter,
                    )?;
                    writeln!(out, "  call void @iris_drop_box(ptr {})", tmp)?;
                }
            }
        }
        IrInstr::MapNew { result, key_ty, .. } => {
            let key_ty = match func.value_type(*result) {
                Some(IrType::Map(key, _)) => key,
                _ => key_ty,
            };
            match KeyOrder::of(key_ty) {
                KeyOrder::Text => {
                    writeln!(out, "  %v{} = call ptr @iris_map_new()", result.0)?;
                }
                order => writeln!(
                    out,
                    "  %v{} = call ptr @iris_map_new_by(i32 {})",
                    result.0, order as i32
                )?,
            }
        }
        IrInstr::MapSet { map, key, value } => {
            let kv = val(*key);
            let kty = func.value_type(*key);
            let key_is_str = matches!(
                inferred_value_type(func, *key, kty).as_ref(),
                Some(IrType::Str)
            );
            let vv = val(*value);
            let vty = func.value_type(*value);
            let val_is_i64 = is_plain_i64(func, *value, emitted_types);
            let key_is_i64 = is_plain_i64(func, *key, emitted_types);
            // A debugger knows the entries of a map, not its flat table.
            let debug = EMIT_DEBUG_LOCATIONS.with(std::cell::Cell::get);
            if key_is_i64 && val_is_i64 && !debug {
                writeln!(
                    out,
                    "  call void @__iris_map_set_i64_i64_fast(ptr {}, i64 {}, i64 {})",
                    val(*map),
                    kv,
                    vv
                )?;
            } else if key_is_str && val_is_i64 {
                writeln!(
                    out,
                    "  call void @iris_map_set_str_i64(ptr {}, ptr {}, i64 {})",
                    val(*map),
                    kv,
                    vv
                )?;
            } else {
                let ptr_v = box_to_ptr(
                    out,
                    func,
                    *value,
                    &vv,
                    vty,
                    emitted_types.get(value).map(|s| s.as_str()),
                    gep_counter,
                )?;
                if key_is_str {
                    writeln!(
                        out,
                        "  call void @iris_map_set_str(ptr {}, ptr {}, ptr {})",
                        val(*map),
                        kv,
                        ptr_v
                    )?;
                } else {
                    let (ptr_k, drop_k) = box_to_ptr_tracked(
                        out,
                        func,
                        *key,
                        &kv,
                        kty,
                        emitted_types.get(key).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    writeln!(
                        out,
                        "  call void @iris_map_set(ptr {}, ptr {}, ptr {})",
                        val(*map),
                        ptr_k,
                        ptr_v
                    )?;
                    if drop_k {
                        writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_k)?;
                    }
                }
            }
        }
        IrInstr::MapGet {
            result,
            map,
            key,
            val_ty: _val_ty,
        } => {
            let kv = val(*key);
            let kty = func.value_type(*key);
            let key_is_str = matches!(
                inferred_value_type(func, *key, kty).as_ref(),
                Some(IrType::Str)
            );
            if unboxed_map_gets.contains(result) {
                let (reader, key_ty) = match key_is_str {
                    true => ("iris_map_get_str_i64", "ptr"),
                    false => ("__iris_map_get_i64_i64_fast", "i64"),
                };
                let kv = match key_is_str {
                    true => kv,
                    false => {
                        coerce_to_type(*key, "i64", consts, func, emitted_types, gep_counter, out)?
                    }
                };
                writeln!(
                    out,
                    "  %mraw_{} = call i32 @{reader}(ptr {}, {key_ty} {}, ptr %mval_{})",
                    result.0,
                    val(*map),
                    kv,
                    result.0
                )?;
                writeln!(out, "  %v{} = icmp ne i32 %mraw_{}, 0", result.0, result.0)?;
            } else if key_is_str {
                // iris_map_get returns an option<T> as an IrisVal*; keep as ptr.
                // IsSome/OptionUnwrap will handle unboxing.
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_map_get_str(ptr {}, ptr {})",
                    result.0,
                    val(*map),
                    kv
                )?;
            } else {
                let (ptr_k, drop_k) = box_to_ptr_tracked(
                    out,
                    func,
                    *key,
                    &kv,
                    kty,
                    emitted_types.get(key).map(|s| s.as_str()),
                    gep_counter,
                )?;
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_map_get(ptr {}, ptr {})",
                    result.0,
                    val(*map),
                    ptr_k
                )?;
                if drop_k {
                    writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_k)?;
                }
            }
        }
        IrInstr::MapContains { result, map, key } => {
            let kv = val(*key);
            let kty = func.value_type(*key);
            let key_is_str = matches!(
                inferred_value_type(func, *key, kty).as_ref(),
                Some(IrType::Str)
            );
            if key_is_str {
                writeln!(
                    out,
                    "  %v{} = call i1 @iris_map_contains_str(ptr {}, ptr {})",
                    result.0,
                    val(*map),
                    kv
                )?;
            } else {
                let (ptr_k, drop_k) = box_to_ptr_tracked(
                    out,
                    func,
                    *key,
                    &kv,
                    kty,
                    emitted_types.get(key).map(|s| s.as_str()),
                    gep_counter,
                )?;
                writeln!(
                    out,
                    "  %v{} = call i1 @iris_map_contains(ptr {}, ptr {})",
                    result.0,
                    val(*map),
                    ptr_k
                )?;
                if drop_k {
                    writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_k)?;
                }
            }
        }
        IrInstr::MapRemove { map, key } => {
            let kv = val(*key);
            let kty = func.value_type(*key);
            let key_is_str = matches!(
                inferred_value_type(func, *key, kty).as_ref(),
                Some(IrType::Str)
            );
            if key_is_str {
                writeln!(
                    out,
                    "  call void @iris_map_remove_str(ptr {}, ptr {})",
                    val(*map),
                    kv
                )?;
            } else {
                let (ptr_k, drop_k) = box_to_ptr_tracked(
                    out,
                    func,
                    *key,
                    &kv,
                    kty,
                    emitted_types.get(key).map(|s| s.as_str()),
                    gep_counter,
                )?;
                writeln!(
                    out,
                    "  call void @iris_map_remove(ptr {}, ptr {})",
                    val(*map),
                    ptr_k
                )?;
                if drop_k {
                    writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_k)?;
                }
            }
        }
        IrInstr::MapLen { result, map } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_map_len(ptr {})",
                result.0,
                val(*map)
            )?;
        }

        // ── Closures ──────────────────────────────────────────────────────
        IrInstr::MakeClosure {
            result,
            fn_name,
            captures,
            ..
        } => {
            let mut cap_args = vec![];
            for c in captures {
                let cv = val(*c);
                let cty = func.value_type(*c);
                let ptr_c = box_to_ptr(
                    out,
                    func,
                    *c,
                    &cv,
                    cty,
                    emitted_types.get(c).map(|s| s.as_str()),
                    gep_counter,
                )?;
                cap_args.push(format!("ptr {}", ptr_c));
            }
            let mut args = vec![
                format!("ptr @{}", fn_name),
                format!("i32 {}", captures.len()),
            ];
            args.extend(cap_args);
            writeln!(
                out,
                "  %v{} = call ptr (ptr, i32, ...) @iris_make_closure({})",
                result.0,
                args.join(", ")
            )?;
        }
        IrInstr::CallClosure {
            result,
            closure,
            args,
            result_ty,
            ..
        } => {
            let closure_v = val(*closure);

            // Extract function pointer from the closure struct.
            *gep_counter += 1;
            let fn_ptr_name = format!("%closure_fn{}", *gep_counter);
            writeln!(
                out,
                "  {} = call ptr @iris_closure_fn(ptr {})",
                fn_ptr_name, closure_v
            )?;

            // Build argument list.
            // Autodetect calling convention from the closure's fn_name:
            // - Lambda functions (__lambda_*) expect (ptr %env, user_args...)
            // - Regular functions expect only (user_args...)
            let is_lambda = closure_fn_map
                .get(closure)
                .map(|n| n.starts_with("__lambda_"))
                .unwrap_or(true); // default to lambda convention for safety
            let mut call_args: Vec<String> = Vec::new();
            if is_lambda {
                call_args.push(format!("ptr {}", closure_v));
            }

            // Add passed arguments (already native-typed in the IR).
            for a in args {
                let av = val(*a);
                let aty = func.value_type(*a);
                let llvm_ty = match aty {
                    Some(t) => llvm_type_complete(t)?,
                    None => "i64".to_owned(),
                };
                call_args.push(format!("{} {}", llvm_ty, av));
            }

            let ret_llvm_ty = llvm_type_complete(result_ty)?;
            let args_str = call_args.join(", ");

            if let Some((elem, len)) = scalar_array_parts(result_ty) {
                *gep_counter += 1;
                let block = format!("%arr_got{gep_counter}");
                writeln!(out, "  {block} = call ptr {fn_ptr_name}({args_str})")?;
                match result {
                    Some(r) => emit_received_array(out, r.0, &block, elem, len)?,
                    None => emit_free_returned_array(out, &block)?,
                }
            } else if let Some(r) = result {
                if ret_llvm_ty == "void" {
                    writeln!(out, "  call void {}({})", fn_ptr_name, args_str)?;
                } else {
                    writeln!(
                        out,
                        "  %v{} = call {} {}({})",
                        r.0, ret_llvm_ty, fn_ptr_name, args_str
                    )?;
                }
            } else {
                writeln!(out, "  call void {}({})", fn_ptr_name, args_str)?;
            }
        }

        // ── Grad / Sparse ─────────────────────────────────────────────────
        IrInstr::MakeGrad {
            result,
            value,
            tangent,
            ..
        } => {
            // value and tangent are f64 dual-number components.
            writeln!(
                out,
                "  %v{} = call ptr @iris_make_grad(double {}, double {})",
                result.0,
                val(*value),
                val(*tangent)
            )?;
        }
        IrInstr::GradValue {
            result, operand, ..
        } => {
            writeln!(
                out,
                "  %v{} = call double @iris_grad_value(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::GradTangent {
            result, operand, ..
        } => {
            writeln!(
                out,
                "  %v{} = call double @iris_grad_tangent(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::TapeRecord {
            result,
            value,
            op,
            parents,
        } => {
            let primal = coerce_scalar_to_f64(*value, consts, func, gep_counter, out)?;
            let op_idx = str_table
                .get(op)
                .copied()
                .ok_or_else(|| CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!("missing reverse-mode AD op string constant '{}'", op),
                })?;
            let op_len = op.len() + 1;
            *gep_counter += 1;
            let op_ptr = format!("%tape_op{}", gep_counter);
            writeln!(
                out,
                "  {} = getelementptr inbounds [{} x i8], ptr @.str.{}, i32 0, i32 0",
                op_ptr, op_len, op_idx
            )?;

            if parents.is_empty() {
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_tape_record(double {}, ptr {}, i64 0, ptr null, ptr null)",
                    result.0, primal, op_ptr
                )?;
            } else {
                // Reserved in the function's entry block (see the preamble).
                let handle_arr = format!("%tape_handles_v{}", result.0);
                let primal_arr = format!("%tape_primals_v{}", result.0);

                for (idx, parent) in parents.iter().enumerate() {
                    *gep_counter += 1;
                    let handle_slot = format!("%tape_handle_slot{}", gep_counter);
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds [{} x ptr], ptr {}, i64 0, i64 {}",
                        handle_slot,
                        parents.len(),
                        handle_arr,
                        idx
                    )?;
                    if emitted_types.get(parent).map(|s| s.as_str()) == Some("ptr") {
                        let parent_handle = coerce_to_type(
                            *parent,
                            "ptr",
                            consts,
                            func,
                            emitted_types,
                            gep_counter,
                            out,
                        )?;
                        writeln!(
                            out,
                            "  store ptr {}, ptr {}, align 8",
                            parent_handle, handle_slot
                        )?;
                    } else {
                        writeln!(out, "  store ptr null, ptr {}, align 8", handle_slot)?;
                    }

                    *gep_counter += 1;
                    let primal_slot = format!("%tape_primal_slot{}", gep_counter);
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds [{} x double], ptr {}, i64 0, i64 {}",
                        primal_slot,
                        parents.len(),
                        primal_arr,
                        idx
                    )?;
                    if emitted_types.get(parent).map(|s| s.as_str()) == Some("ptr") {
                        writeln!(out, "  store double 0.0, ptr {}, align 8", primal_slot)?;
                    } else {
                        let parent_primal =
                            coerce_scalar_to_f64(*parent, consts, func, gep_counter, out)?;
                        writeln!(
                            out,
                            "  store double {}, ptr {}, align 8",
                            parent_primal, primal_slot
                        )?;
                    }
                }

                *gep_counter += 1;
                let handle_base = format!("%tape_handles_base{}", gep_counter);
                writeln!(
                    out,
                    "  {} = getelementptr inbounds [{} x ptr], ptr {}, i64 0, i64 0",
                    handle_base,
                    parents.len(),
                    handle_arr
                )?;
                *gep_counter += 1;
                let primal_base = format!("%tape_primal_base{}", gep_counter);
                writeln!(
                    out,
                    "  {} = getelementptr inbounds [{} x double], ptr {}, i64 0, i64 0",
                    primal_base,
                    parents.len(),
                    primal_arr
                )?;
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_tape_record(double {}, ptr {}, i64 {}, ptr {}, ptr {})",
                    result.0,
                    primal,
                    op_ptr,
                    parents.len(),
                    handle_base,
                    primal_base
                )?;
            }
        }
        IrInstr::Backward { result, loss } => {
            if emitted_types.get(loss).map(|s| s.as_str()) != Some("ptr") {
                return Err(CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: "reverse-mode AD backward requires a lowered tape handle; use tape(...) on leaf values before calling backward(...)".into(),
                });
            }
            let loss_handle =
                coerce_to_type(*loss, "ptr", consts, func, emitted_types, gep_counter, out)?;
            writeln!(out, "  call void @iris_backward(ptr {})", loss_handle)?;
            emit_zero_value(*result, emitted_types, out)?;
        }
        IrInstr::TapeGrad { result, tape_node } => {
            if emitted_types.get(tape_node).map(|s| s.as_str()) != Some("ptr") {
                return Err(CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: "reverse-mode AD grad requires a lowered tape handle; use tape(...) on differentiable leaf values before calling grad(...)".into(),
                });
            }
            let tape_handle = coerce_to_type(
                *tape_node,
                "ptr",
                consts,
                func,
                emitted_types,
                gep_counter,
                out,
            )?;
            writeln!(
                out,
                "  %v{} = call double @iris_tape_grad(ptr {})",
                result.0, tape_handle
            )?;
        }
        IrInstr::Sparsify {
            result, operand, ..
        } => {
            let helper = match func.value_type(*operand) {
                Some(IrType::Tensor { .. }) => "iris_tensor_sparsify",
                _ => "iris_sparsify",
            };
            let dense = val(*operand);
            writeln!(out, "  %v{} = call ptr @{helper}(ptr {dense})", result.0)?;
        }
        IrInstr::Densify {
            result, operand, ..
        } => {
            // Reconstructs the dense list, which is what the name, the documented
            // signature and this runtime function all mean. The non-zero count is
            // SparseNnz below.
            writeln!(
                out,
                "  %v{} = call ptr @iris_densify(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::SparseNnz { result, operand } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_sparse_nnz(ptr {})",
                result.0,
                val(*operand)
            )?;
        }

        // ── I/O ────────────────────────────────────────────────────────────
        IrInstr::Print { operand } => {
            // Typed print: use specialised helper for scalars.
            let oty = inferred_value_type(func, *operand, func.value_type(*operand));

            // The helper used to be chosen from the *IR* type alone, which is a
            // claim about the value rather than a fact about how it was
            // emitted. An `option<i64>` is a boxed value emitted as `ptr`, so
            // selecting `iris_print_i64` produced
            //
            //   '%v8' defined with type 'ptr' but expected 'i64'
            //
            // and clang rejected the module -- then `--emit eval` fell back to
            // the interpreter, which crashed, so the reported symptom was a
            // segfault rather than a type error. `println` on *any* option was
            // broken natively, not just the three constructs first reported.
            // See known-issues #51.
            //
            // A value emitted as `ptr` is a boxed `IrisVal`, and `iris_print`
            // dispatches on its tag -- printing `some(6)` / `none` for options,
            // and matching the interpreter exactly. `Str` is the exception: it
            // is emitted as `ptr` but is a raw `char*`, not a boxed value, so it
            // keeps its own helper.
            let emitted_is_ptr = emitted_types
                .get(operand)
                .map(|t| t == "ptr")
                .unwrap_or(false);
            let is_str = matches!(oty.as_ref(), Some(IrType::Str));
            if emitted_is_ptr && !is_str {
                // The pointer is the *container* (an `IrisOption*`, `IrisList*`
                // and so on), not an `IrisVal*`. Passing it to `iris_print`
                // straight printed a raw address -- `<val:-399122687>` where the
                // interpreter says `some(42)`. Box it first so the tag is
                // present for `iris_print` to dispatch on.
                let boxer = oty.as_ref().and_then(text_box_helper);
                match boxer {
                    Some(f) => {
                        *gep_counter += 1;
                        let boxed = format!("%boxprint{}", gep_counter);
                        writeln!(out, "  {} = call ptr @{}(ptr {})", boxed, f, val(*operand))?;
                        writeln!(out, "  call void @iris_print(ptr {})", boxed)?;
                        // As for `ValueToStr`: the box is this print's alone.
                        writeln!(out, "  call void @iris_drop_box(ptr {})", boxed)?;
                    }
                    // Already an `IrisVal*` (or something opaque): print as is.
                    None => {
                        writeln!(out, "  call void @iris_print(ptr {})", val(*operand))?;
                    }
                }
                return Ok(());
            }

            match oty.as_ref() {
                Some(IrType::Scalar(DType::I64)) => {
                    writeln!(out, "  call void @iris_print_i64(i64 {})", val(*operand))?;
                }
                Some(IrType::Scalar(DType::I32)) => {
                    writeln!(out, "  call void @iris_print_i32(i32 {})", val(*operand))?;
                }
                Some(IrType::Scalar(DType::F64)) => {
                    writeln!(out, "  call void @iris_print_f64(double {})", val(*operand))?;
                }
                Some(IrType::Scalar(DType::F32)) => {
                    writeln!(out, "  call void @iris_print_f32(float {})", val(*operand))?;
                }
                // The narrow integers, widened as `ValueToStr` widens them:
                // they fell through to `iris_print(ptr)`, handed a raw `i8`
                // (`println(b)` of a `u8` was invalid LLVM; known-issues #166).
                Some(IrType::Scalar(
                    d @ (DType::U8 | DType::I8 | DType::U32 | DType::U64 | DType::USize),
                )) => {
                    let from = llvm_type_complete(&IrType::Scalar(*d))?;
                    let arg = if from == "i64" {
                        val(*operand)
                    } else {
                        let tmp = format!("%wide{}", gep_counter);
                        *gep_counter += 1;
                        let ext = if matches!(d, DType::I8) {
                            "sext"
                        } else {
                            "zext"
                        };
                        writeln!(out, "  {} = {} {} {} to i64", tmp, ext, from, val(*operand))?;
                        tmp
                    };
                    let f = if matches!(d, DType::U64 | DType::USize) {
                        "iris_print_u64"
                    } else {
                        "iris_print_i64"
                    };
                    writeln!(out, "  call void @{f}(i64 {})", arg)?;
                }
                Some(IrType::Scalar(DType::Bool)) => {
                    writeln!(
                        out,
                        "  %bool{} = zext i1 {} to i32",
                        *gep_counter,
                        val(*operand)
                    )?;
                    writeln!(
                        out,
                        "  call void @iris_print_bool(i32 %bool{})",
                        *gep_counter
                    )?;
                    *gep_counter += 1;
                }
                Some(IrType::Str) => {
                    writeln!(out, "  call void @iris_print_str(ptr {})", val(*operand))?;
                }
                // Option<Scalar> — MapGet/ListGet eagerly unbox to the scalar type.
                Some(IrType::Option(inner)) => match inner.as_ref() {
                    IrType::Scalar(DType::I64) => {
                        writeln!(out, "  call void @iris_print_i64(i64 {})", val(*operand))?;
                    }
                    IrType::Scalar(DType::I32) => {
                        writeln!(out, "  call void @iris_print_i32(i32 {})", val(*operand))?;
                    }
                    IrType::Scalar(DType::F64) => {
                        writeln!(out, "  call void @iris_print_f64(double {})", val(*operand))?;
                    }
                    IrType::Scalar(DType::F32) => {
                        writeln!(out, "  call void @iris_print_f32(float {})", val(*operand))?;
                    }
                    IrType::Scalar(DType::Bool) => {
                        writeln!(
                            out,
                            "  %bool{} = zext i1 {} to i32",
                            *gep_counter,
                            val(*operand)
                        )?;
                        writeln!(
                            out,
                            "  call void @iris_print_bool(i32 %bool{})",
                            *gep_counter
                        )?;
                        *gep_counter += 1;
                    }
                    IrType::Str => {
                        writeln!(out, "  call void @iris_print_str(ptr {})", val(*operand))?;
                    }
                    _ => {
                        writeln!(out, "  call void @iris_print(ptr {})", val(*operand))?;
                    }
                },
                _ => {
                    // IR type unknown — check emitted LLVM type; ptr means string
                    let ety = emitted_types.get(operand).map(|s| s.as_str());
                    match ety {
                        Some("i64") => {
                            writeln!(out, "  call void @iris_print_i64(i64 {})", val(*operand))?;
                        }
                        Some("i32") => {
                            writeln!(out, "  call void @iris_print_i32(i32 {})", val(*operand))?;
                        }
                        Some("double") => {
                            writeln!(out, "  call void @iris_print_f64(double {})", val(*operand))?;
                        }
                        Some("float") => {
                            writeln!(out, "  call void @iris_print_f32(float {})", val(*operand))?;
                        }
                        Some("i1") => {
                            writeln!(
                                out,
                                "  %bool{} = zext i1 {} to i32",
                                *gep_counter,
                                val(*operand)
                            )?;
                            writeln!(
                                out,
                                "  call void @iris_print_bool(i32 %bool{})",
                                *gep_counter
                            )?;
                            *gep_counter += 1;
                        }
                        Some("ptr") => {
                            // For ptr-typed values (list, str, map, etc.), box and use generic print.
                            let (boxed, did_alloc) = box_to_ptr_tracked(
                                out,
                                func,
                                *operand,
                                &val(*operand),
                                func.value_type(*operand),
                                emitted_types.get(operand).map(|s| s.as_str()),
                                gep_counter,
                            )?;
                            writeln!(out, "  call void @iris_print(ptr {})", boxed)?;
                            if did_alloc {
                                writeln!(out, "  call void @iris_drop_box(ptr {})", boxed)?;
                            }
                        }
                        _ => {
                            writeln!(out, "  call void @iris_print(ptr {})", val(*operand))?;
                        }
                    }
                }
            }
        }
        IrInstr::Panic { msg, .. } => {
            // iris_panic is declared noreturn; LLVM will treat this as a terminating call.
            // We emit unreachable so the block has a proper terminator after it.
            writeln!(out, "  call void @iris_panic(ptr {})", val(*msg))?;
            writeln!(out, "  unreachable")?;
        }
        IrInstr::ReadLine { result } => {
            writeln!(out, "  %v{} = call ptr @iris_read_line()", result.0)?;
        }
        IrInstr::ReadI64 { result } => {
            writeln!(out, "  %v{} = call i64 @iris_read_i64()", result.0)?;
        }
        IrInstr::ReadF64 { result } => {
            writeln!(out, "  %v{} = call double @iris_read_f64()", result.0)?;
        }
        IrInstr::ParseI64 { result, operand } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_parse_i64(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::ParseF64 { result, operand } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_parse_f64(ptr {})",
                result.0,
                val(*operand)
            )?;
        }
        IrInstr::ValueToStr { result, operand } => {
            let oty = inferred_value_type(func, *operand, func.value_type(*operand));
            // Check the actual emitted LLVM type; if it's ptr but IR thinks scalar,
            // insert a ptrtoint before calling the typed to_str function.
            let emitted_ty = emitted_types.get(operand).map(|s| s.as_str());

            // A boxed container has no scalar to convert. `to_str(s.find(..))`
            // used to ptrtoint the option and print the address --
            // `find: 81260032` where the interpreter says `find: some(6)`.
            // Same defect as `Print` had, in the sibling function; box the
            // container and use the generic converter, which formats it exactly
            // as the interpreter does. See known-issues #51.
            let container_boxer = oty.as_ref().and_then(text_box_helper);
            if emitted_ty == Some("ptr") {
                if let Some(boxer) = container_boxer {
                    // The operand is the container itself (`iris_str_find`
                    // returns `IrisOption*`), so box it before the converter,
                    // which dispatches on the boxed tag.
                    *gep_counter += 1;
                    let boxed = format!("%boxstr{}", gep_counter);
                    writeln!(
                        out,
                        "  {} = call ptr @{}(ptr {})",
                        boxed,
                        boxer,
                        val(*operand)
                    )?;
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_value_to_str(ptr {})",
                        result.0, boxed
                    )?;
                    // The box retained the container: drop it, which drops that
                    // reference too. It leaked, with the container, on every
                    // `to_str` of one (2000 objects for 2000 calls; #166). A
                    // new box is not yet counted, so `iris_release` would not
                    // free it: `iris_drop_box` frees either kind.
                    writeln!(out, "  call void @iris_drop_box(ptr {})", boxed)?;
                    // The result's emitted type is already registered as `ptr`
                    // by the pre-pass that walks every instruction.
                    return Ok(());
                }
            }

            match oty.as_ref() {
                Some(IrType::Scalar(DType::I64)) => {
                    let arg = if emitted_ty == Some("ptr") {
                        let tmp = format!("%cast{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(out, "  {} = ptrtoint ptr {} to i64", tmp, val(*operand))?;
                        tmp
                    } else {
                        val(*operand)
                    };
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_i64_to_str(i64 {})",
                        result.0, arg
                    )?;
                }
                Some(IrType::Scalar(DType::I32)) => {
                    let arg = if emitted_ty == Some("ptr") {
                        let tmp = format!("%cast{}", gep_counter);
                        *gep_counter += 1;
                        writeln!(out, "  {} = ptrtoint ptr {} to i32", tmp, val(*operand))?;
                        tmp
                    } else {
                        val(*operand)
                    };
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_i32_to_str(i32 {})",
                        result.0, arg
                    )?;
                }
                // The narrow integers, widened: they fell through to the boxed
                // converter, which was handed a raw `i8`.
                Some(IrType::Scalar(
                    d @ (DType::U8 | DType::I8 | DType::U32 | DType::U64 | DType::USize),
                )) if emitted_ty != Some("ptr") => {
                    let from = llvm_type_complete(&IrType::Scalar(*d))?;
                    let arg = if from == "i64" {
                        val(*operand)
                    } else {
                        let tmp = format!("%wide{}", gep_counter);
                        *gep_counter += 1;
                        let ext = if matches!(d, DType::I8) {
                            "sext"
                        } else {
                            "zext"
                        };
                        writeln!(out, "  {} = {} {} {} to i64", tmp, ext, from, val(*operand))?;
                        tmp
                    };
                    let f = if matches!(d, DType::U64 | DType::USize) {
                        "iris_u64_to_str"
                    } else {
                        "iris_i64_to_str"
                    };
                    writeln!(out, "  %v{} = call ptr @{f}(i64 {})", result.0, arg)?;
                }
                Some(IrType::Scalar(DType::F64)) => {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_f64_to_str(double {})",
                        result.0,
                        val(*operand)
                    )?;
                }
                Some(IrType::Scalar(DType::F32)) => {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_f32_to_str(float {})",
                        result.0,
                        val(*operand)
                    )?;
                }
                Some(IrType::Scalar(DType::Bool)) => {
                    writeln!(
                        out,
                        "  %bool{} = zext i1 {} to i32",
                        gep_counter,
                        val(*operand)
                    )?;
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_bool_to_str(i32 %bool{})",
                        result.0, *gep_counter
                    )?;
                    *gep_counter += 1;
                }
                Some(IrType::Str) => {
                    writeln!(
                        out,
                        "  %v{} = call ptr @iris_str_to_str(ptr {})",
                        result.0,
                        val(*operand)
                    )?;
                }
                _ => {
                    // IR type unknown — fall back to emitted LLVM type
                    match emitted_ty {
                        Some("i64") => {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_i64_to_str(i64 {})",
                                result.0,
                                val(*operand)
                            )?;
                        }
                        Some("i32") => {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_i32_to_str(i32 {})",
                                result.0,
                                val(*operand)
                            )?;
                        }
                        Some("double") => {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_f64_to_str(double {})",
                                result.0,
                                val(*operand)
                            )?;
                        }
                        Some("float") => {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_f32_to_str(float {})",
                                result.0,
                                val(*operand)
                            )?;
                        }
                        Some("i1") => {
                            writeln!(
                                out,
                                "  %bool{} = zext i1 {} to i32",
                                gep_counter,
                                val(*operand)
                            )?;
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_bool_to_str(i32 %bool{})",
                                result.0, *gep_counter
                            )?;
                            *gep_counter += 1;
                        }
                        _ => {
                            writeln!(
                                out,
                                "  %v{} = call ptr @iris_value_to_str(ptr {})",
                                result.0,
                                val(*operand)
                            )?;
                        }
                    }
                }
            }
        }

        // ── Barrier ───────────────────────────────────────────────────────
        IrInstr::Barrier => {
            writeln!(out, "  call void @iris_barrier()")?;
        }

        // ── Phase 56: File I/O ─────────────────────────────────────────────
        IrInstr::FileReadAll { result, path } => {
            // `iris_file_read_all` returns an `IrisResult*` that is already
            // ok-or-err — see iris_runtime.c, which returns
            // `iris_make_err(...)` for every failure path.
            //
            // This used to null-check the return and re-wrap it: on the
            // non-null branch it did `iris_make_ok(iris_box_str(result))`. Since
            // an err result is *also* non-null, a missing file took the ok
            // branch and got wrapped a second time, so `is_ok(...)` reported
            // `true` for a file that does not exist. Codegen was written against
            // an older `char*`-returning signature and never updated.
            //
            // Pass the result through unchanged.
            writeln!(
                out,
                "  %v{} = call ptr @iris_file_read_all(ptr {})",
                result.0,
                val(*path)
            )?;
        }
        IrInstr::FileWriteAll {
            result,
            path,
            content,
        } => {
            // Same as FileReadAll above: `iris_file_write_all` returns an
            // `IrisResult*` that is already ok-or-err, and an err result is
            // non-null, so the old null-check-and-rewrap reported success for
            // every failed write.
            writeln!(
                out,
                "  %v{} = call ptr @iris_file_write_all(ptr {}, ptr {})",
                result.0,
                val(*path),
                val(*content)
            )?;
        }
        IrInstr::FileExists { result, path } => {
            writeln!(
                out,
                "  %v{}_raw = call i32 @iris_file_exists(ptr {})",
                result.0,
                val(*path)
            )?;
            writeln!(out, "  %v{} = trunc i32 %v{}_raw to i1", result.0, result.0)?;
        }
        IrInstr::FileLines { result, path } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_file_lines(ptr {})",
                result.0,
                val(*path)
            )?;
        }

        // Database operations
        IrInstr::DbOpen { result, path } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_db_open(ptr {})",
                result.0,
                val(*path)
            )?;
        }
        IrInstr::DbExec { result, db, sql } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_db_exec(i64 {}, ptr {})",
                result.0,
                val(*db),
                val(*sql)
            )?;
        }
        IrInstr::DbExecParams {
            result,
            db,
            sql,
            params,
        } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_db_exec_params(i64 {}, ptr {}, ptr {})",
                result.0,
                val(*db),
                val(*sql),
                val(*params)
            )?;
        }
        IrInstr::DbQuery { result, db, sql } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_db_query(i64 {}, ptr {})",
                result.0,
                val(*db),
                val(*sql)
            )?;
        }
        IrInstr::DbQueryParams {
            result,
            db,
            sql,
            params,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_db_query_params(i64 {}, ptr {}, ptr {})",
                result.0,
                val(*db),
                val(*sql),
                val(*params)
            )?;
        }
        IrInstr::DbClose { result, db } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_db_close(i64 {})",
                result.0,
                val(*db)
            )?;
        }

        // ── Phase 58: Extended collections ────────────────────────────────
        IrInstr::ListContains {
            result,
            list,
            value,
        } => {
            let vv = val(*value);
            let vty = func.value_type(*value);
            let (ptr_v, did_alloc) = box_to_ptr_tracked(
                out,
                func,
                *value,
                &vv,
                vty,
                emitted_types.get(value).map(|s| s.as_str()),
                gep_counter,
            )?;
            writeln!(
                out,
                "  %v{} = call i1 @iris_list_contains(ptr {}, ptr {})",
                result.0,
                val(*list),
                ptr_v
            )?;
            if did_alloc {
                writeln!(out, "  call void @iris_drop_box(ptr {})", ptr_v)?;
            }
        }
        IrInstr::ListSort { list } => {
            writeln!(out, "  call void @iris_list_sort(ptr {})", val(*list))?;
        }
        IrInstr::MapKeys { result, map } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_map_keys(ptr {})",
                result.0,
                val(*map)
            )?;
        }
        IrInstr::MapValues { result, map } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_map_values(ptr {})",
                result.0,
                val(*map)
            )?;
        }
        IrInstr::ListConcat { result, lhs, rhs } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_list_concat(ptr {}, ptr {})",
                result.0,
                val(*lhs),
                val(*rhs)
            )?;
        }
        IrInstr::ListSlice {
            result,
            list,
            start,
            end,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_list_slice(ptr {}, i64 {}, i64 {})",
                result.0,
                val(*list),
                val(*start),
                val(*end)
            )?;
        }

        // ── Phase 59: Process / environment ──────────────────────────────
        IrInstr::ProcessExit { code } => {
            let status = format!("%exit_{}", out.len());
            writeln!(out, "  {status} = trunc i64 {} to i32", val(*code))?;
            writeln!(out, "  call void @exit(i32 {status})")?;
            writeln!(out, "  unreachable")?;
        }
        IrInstr::ProcessArgs { result } => {
            writeln!(out, "  %v{} = call ptr @iris_process_args()", result.0)?;
        }
        IrInstr::EnvVar { result, name } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_env_var(ptr {})",
                result.0,
                val(*name)
            )?;
        }
        // Phase 61: Pattern matching helpers
        IrInstr::GetVariantTag { result, operand } => {
            // A data-free enum variant is emitted as a bare `i64` tag, so
            // passing it straight to a `ptr` parameter produced
            //
            //   %v4 = call i64 @iris_get_variant_tag(ptr %v0)   ; %v0 is i64
            //
            // which clang rejected. `coerce_to_type` inserts the `inttoptr`
            // that the surrounding code was already emitting for the same value
            // two lines later. See known-issues #51.
            let op = coerce_to_type(
                *operand,
                "ptr",
                consts,
                func,
                emitted_types,
                gep_counter,
                out,
            )?;
            writeln!(
                out,
                "  %v{} = call i64 @__iris_get_variant_tag_fast(ptr {})",
                result.0, op
            )?;
        }
        IrInstr::StrEq { result, lhs, rhs } => {
            writeln!(
                out,
                "  %v{} = call i1 @iris_str_eq(ptr {}, ptr {})",
                result.0,
                val(*lhs),
                val(*rhs)
            )?;
        }
        // Phase 83: GC retain/release
        IrInstr::Retain { ptr } => {
            let emitted_ptr = emitted_types.get(ptr).map(|s| s == "ptr").unwrap_or(false);
            if emitted_ptr {
                if let Some(kind) = func.value_type(*ptr).and_then(runtime_rc_kind_for_type) {
                    let mut target = val(*ptr);
                    // GC inserts this retain immediately after a borrowed extern
                    // result. A dispatched IRIS handler already returns +1, even
                    // when it resumes with an argument. The same extern can be
                    // called outside the handler, so check the active frame.
                    if let Some(IrInstr::CallExtern {
                        result: Some(r),
                        name,
                        ..
                    }) = previous
                    {
                        if r == ptr && has_effect_handler(module, name) {
                            let idx = str_table[name];
                            let id = r.0;
                            writeln!(
                                out,
                                "  %handler_{id} = call ptr @iris_find_handler_fn(ptr @.str.{idx})"
                            )?;
                            writeln!(out, "  %external_{id} = icmp eq ptr %handler_{id}, null")?;
                            writeln!(out, "  %borrowed_{id} = select i1 %external_{id}, ptr {target}, ptr null")?;
                            target = format!("%borrowed_{id}");
                        }
                    }
                    writeln!(
                        out,
                        "  call void @iris_retain_kind(ptr {target}, i32 {kind})"
                    )?;
                }
            }
        }
        IrInstr::Release { ptr, ty } => {
            let emitted_ptr = emitted_types.get(ptr).map(|s| s == "ptr").unwrap_or(false);
            if emitted_ptr {
                let kind = runtime_rc_kind_for_type(ty)
                    .or_else(|| func.value_type(*ptr).and_then(runtime_rc_kind_for_type));
                if let Some(kind) = kind {
                    writeln!(
                        out,
                        "  call void @iris_release_kind(ptr {}, i32 {})",
                        val(*ptr),
                        kind
                    )?;
                }
            }
        }
        // Phase 81: FFI extern calls — route through effect handler dispatch.
        IrInstr::CallExtern {
            result,
            name,
            args,
            ret_ty,
        } => {
            let llvm_ret = llvm_extern_ret_type(ret_ty)?;
            let nargs = args.len();
            // Cell slots are allocated once in the entry block. Before a
            // frame is freed, invalidate just the pointers it owns so that
            // later CellNew/Return cleanup cannot release recycled addresses.
            if name == "iris_ui_pool_destroy" && nargs == 1 {
                for &(cell, _) in heap_cells {
                    writeln!(
                        out,
                        "  call void @iris_ui_pool_clear_cell(i64 {}, ptr %v{})",
                        val(args[0]),
                        cell.0
                    )?;
                }
            }

            // Only an operation that some `handle` of this module names can
            // be intercepted. Any other is a plain typed call.
            if !has_effect_handler(module, name) {
                let arg_list = args
                    .iter()
                    .map(|a| {
                        let ty = emitted_types
                            .get(a)
                            .cloned()
                            .or_else(|| {
                                func.value_type(*a).and_then(|t| llvm_type_complete(t).ok())
                            })
                            .unwrap_or_else(|| "i64".to_owned());
                        format!("{} {}", ty, val(*a))
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                match result {
                    Some(r) if llvm_ret != "void" => {
                        writeln!(
                            out,
                            "  %v{} = call {} @{}({})",
                            r.0, llvm_ret, name, arg_list
                        )?;
                    }
                    _ => {
                        writeln!(out, "  call {} @{}({})", llvm_ret, name, arg_list)?;
                    }
                }
                return Ok(());
            }

            // A miss means the string-collection pass never saw this extern call.
            // Falling back to index 0 silently passed an unrelated string as the
            // effect name, which surfaced at runtime as "no handler for effect ','"
            // — a wrong answer instead of an error. Fail loudly instead.
            let name_idx = *str_table
                .get(name)
                .ok_or_else(|| CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!(
                        "internal: extern name '{}' is missing from the string constant table",
                        name
                    ),
                })?;

            // Pack args into an i64 array for the dispatch function.
            *gep_counter += 1;
            let args_buf_idx = *gep_counter;
            if nargs > 0 {
                writeln!(
                    out,
                    "  %_eff_args_{} = alloca [{} x i64], align 8",
                    args_buf_idx, nargs
                )?;
                for (i, a) in args.iter().enumerate() {
                    let arg_val = val(*a);
                    // Every value is typed; one lowering left without a
                    // type would be its defect (E0900 there), not this one's.
                    let arg_llvm_ty = func
                        .value_type(*a)
                        .and_then(|t| llvm_type_complete(t).ok())
                        .unwrap_or_else(|| "ptr".to_owned());
                    let i64_val = if arg_llvm_ty == "i64" {
                        arg_val.to_string()
                    } else if arg_llvm_ty == "double" {
                        *gep_counter += 1;
                        let tmp = format!("%_eff_f2i_{}", gep_counter);
                        writeln!(out, "  {} = bitcast double {} to i64", tmp, arg_val)?;
                        tmp
                    } else if matches!(arg_llvm_ty.as_str(), "i1" | "i8" | "i16" | "i32") {
                        // A narrower integer widens; `ptrtoint` would reject it
                        // (a `bool` effect argument failed codegen, #144).
                        *gep_counter += 1;
                        let tmp = format!("%_eff_x2i_{}", gep_counter);
                        let op = if arg_llvm_ty == "i1" { "zext" } else { "sext" };
                        writeln!(out, "  {} = {} {} {} to i64", tmp, op, arg_llvm_ty, arg_val)?;
                        tmp
                    } else if arg_llvm_ty == "float" {
                        *gep_counter += 1;
                        let bits = format!("%_eff_fb_{}", gep_counter);
                        writeln!(out, "  {} = bitcast float {} to i32", bits, arg_val)?;
                        *gep_counter += 1;
                        let tmp = format!("%_eff_f2i_{}", gep_counter);
                        writeln!(out, "  {} = zext i32 {} to i64", tmp, bits)?;
                        tmp
                    } else {
                        // ptr or other → ptrtoint to i64
                        *gep_counter += 1;
                        let tmp = format!("%_eff_p2i_{}", gep_counter);
                        writeln!(
                            out,
                            "  {} = ptrtoint {} {} to i64",
                            tmp, arg_llvm_ty, arg_val
                        )?;
                        tmp
                    };
                    *gep_counter += 1;
                    writeln!(
                        out,
                        "  %_eff_ap_{} = getelementptr [{} x i64], ptr %_eff_args_{}, i32 0, i32 {}",
                        gep_counter, nargs, args_buf_idx, i
                    )?;
                    writeln!(out, "  store i64 {}, ptr %_eff_ap_{}", i64_val, gep_counter)?;
                }
            }

            // Allocate a Continuation on the stack for resume support.
            *gep_counter += 1;
            let cont_var = format!("%_cont_{}", gep_counter);
            writeln!(out, "  {} = alloca %Continuation, align 8", cont_var)?;
            writeln!(
                out,
                "  store %Continuation {{ i32 0, i64 0 }}, ptr {}",
                cont_var
            )?;

            // Call the dispatch function.
            let args_buf_str = if nargs > 0 {
                format!("%_eff_args_{}", args_buf_idx)
            } else {
                "null".to_string()
            };

            // LLVM has no copy instruction, so `%vN = %_eff_result_M` is not
            // valid IR. When the dispatch already returns the expected type,
            // name the call's destination directly rather than aliasing it
            // afterwards; every other type still goes through a real cast below.
            let result_i64 = match result {
                Some(r) if llvm_ret == "i64" => format!("%v{}", r.0),
                _ => format!("%_eff_result_{}", gep_counter),
            };
            // Without a handler in force, the operation itself is called,
            // through an adapter: a function linked in, or the weak stub.
            writeln!(
                out,
                "  {result_i64} = call i64 @iris_effect_dispatch_or_call(ptr @.str.{name_idx}, ptr @{name}{HANDLER_ADAPTER_SUFFIX}, ptr {cont_var}, ptr {args_buf_str})",
            )?;

            // Cast the i64 result to the expected return type.
            if let Some(r) = result {
                if llvm_ret == "i64" {
                    // Nothing to do: the call above wrote straight into %v{r}.
                } else if llvm_ret == "ptr" {
                    writeln!(out, "  %v{} = inttoptr i64 {} to ptr", r.0, result_i64)?;
                } else if llvm_ret == "double" {
                    writeln!(out, "  %v{} = bitcast i64 {} to double", r.0, result_i64)?;
                } else if llvm_ret == "i32" {
                    writeln!(out, "  %v{} = trunc i64 {} to i32", r.0, result_i64)?;
                } else if llvm_ret == "i1" {
                    writeln!(out, "  %v{} = trunc i64 {} to i1", r.0, result_i64)?;
                } else if matches!(llvm_ret.as_str(), "i8" | "i16") {
                    writeln!(
                        out,
                        "  %v{} = trunc i64 {} to {}",
                        r.0, result_i64, llvm_ret
                    )?;
                } else if llvm_ret == "float" {
                    *gep_counter += 1;
                    let bits = format!("%_eff_rb_{}", gep_counter);
                    writeln!(out, "  {} = trunc i64 {} to i32", bits, result_i64)?;
                    writeln!(out, "  %v{} = bitcast i32 {} to float", r.0, bits)?;
                } else {
                    // Fallback: bitcast or inttoptr
                    writeln!(
                        out,
                        "  %v{} = inttoptr i64 {} to {}",
                        r.0, result_i64, llvm_ret
                    )?;
                }
            }
        }
        // Phase 88: TCP network I/O
        IrInstr::TcpConnect { result, host, port } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_tcp_connect(ptr {}, i64 {})",
                result.0,
                val(*host),
                val(*port)
            )?;
        }
        IrInstr::TcpListen { result, port } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_tcp_listen(i64 {})",
                result.0,
                val(*port)
            )?;
        }
        IrInstr::TcpAccept { result, listener } => {
            writeln!(
                out,
                "  %v{} = call i64 @iris_tcp_accept(i64 {})",
                result.0,
                val(*listener)
            )?;
        }
        IrInstr::TcpRead { result, conn } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_tcp_read(i64 {})",
                result.0,
                val(*conn)
            )?;
        }
        IrInstr::TcpWrite { conn, data } => {
            writeln!(
                out,
                "  call void @iris_tcp_write(i64 {}, ptr {})",
                val(*conn),
                val(*data)
            )?;
        }
        IrInstr::TcpClose { conn } => {
            writeln!(out, "  call void @iris_tcp_close(i64 {})", val(*conn))?;
        }
        IrInstr::StrSplit {
            result,
            str_val,
            delim,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_split(ptr {}, ptr {})",
                result.0,
                val(*str_val),
                val(*delim)
            )?;
        }
        IrInstr::StrJoin {
            result,
            list_val,
            delim,
        } => {
            writeln!(
                out,
                "  %v{} = call ptr @iris_str_join(ptr {}, ptr {})",
                result.0,
                val(*list_val),
                val(*delim)
            )?;
        }
        IrInstr::NowMs { result } => {
            writeln!(out, "  %v{} = call i64 @iris_now_ms()", result.0)?;
        }
        IrInstr::SleepMs { result, ms } => {
            writeln!(out, "  call void @iris_sleep_ms(i64 {})", val(*ms))?;
            writeln!(out, "  %v{} = add i64 0, 0", result.0)?;
        }
        // ── Trait objects ─────────────────────────────────────────────────
        //
        // A trait object is a two-word value: `{ ptr data, ptr vtable }`. These
        // two instructions were empty no-ops, so every value they should have
        // defined dangled and any module using `dyn Trait` failed verification.
        // `--emit eval` builds natively and falls back to the interpreter, so
        // the failure looked like an interpreter-only feature rather than a
        // missing backend. See known-issues #18b.
        IrInstr::MakeTraitObject {
            result,
            value,
            target_trait,
            concrete_ty,
            ..
        } => {
            let data = val(*value);
            writeln!(out, "  call void @iris_set_alloc_site(i64 {instr_loc})")?;
            writeln!(out, "  %v{} = call ptr @iris_alloc_bytes(i64 16)", result.0)?;
            writeln!(out, "  store ptr {}, ptr %v{}, align 8", data, result.0)?;
            writeln!(
                out,
                "  %tovt{r} = getelementptr inbounds ptr, ptr %v{r}, i32 1",
                r = result.0
            )?;
            writeln!(
                out,
                "  store ptr @vt_{}_{}, ptr %tovt{}, align 8",
                target_trait, concrete_ty, result.0
            )?;
            writeln!(
                out,
                "  call void @iris_register_native_drop(ptr %v{}, ptr @iris_trait_object_drop)",
                result.0
            )?;
        }

        IrInstr::DynCall {
            result,
            obj,
            method_name,
            args,
            result_ty,
        } => {
            let obj_ty = inferred_value_type(func, *obj, func.value_type(*obj));
            let methods = match obj_ty.as_ref() {
                Some(ty @ IrType::TraitObject { name, .. }) => vtable_methods(module, name, ty),
                _ => {
                    return Err(CodegenError::Unsupported {
                        backend: "llvm".into(),
                        detail: format!(
                            "dynamic call to `{}` on a value that is not a trait object",
                            method_name
                        ),
                    })
                }
            };
            let slot = methods
                .iter()
                .position(|m| &m.name == method_name)
                .or((method_name == DYN_DROP).then_some(methods.len()))
                .ok_or_else(|| CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!(
                        "method `{}` is not a slot of this trait object (has: {})",
                        method_name,
                        methods
                            .iter()
                            .map(|m| m.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                })?;

            let n = *gep_counter;
            *gep_counter += 1;
            let ov = val(*obj);
            // self: the data pointer, or, for `self: &mut Self`, the place
            // in the object that holds it, which is a cell like any other.
            let lent = methods
                .get(slot)
                .and_then(|m| m.params.first())
                .is_some_and(|p| matches!(p, IrType::MutRef(_)));
            let receiver = match lent {
                true => ov.clone(),
                false => {
                    writeln!(out, "  %dcd{} = load ptr, ptr {}, align 8", n, ov)?;
                    format!("%dcd{n}")
                }
            };
            // vtable pointer
            writeln!(
                out,
                "  %dcvp{} = getelementptr inbounds ptr, ptr {}, i32 1",
                n, ov
            )?;
            writeln!(out, "  %dcvt{n} = load ptr, ptr %dcvp{n}, align 8", n = n)?;
            // slot -> function pointer
            writeln!(
                out,
                "  %dcs{n} = getelementptr inbounds [{len} x ptr], ptr %dcvt{n}, i32 0, i32 {slot}",
                n = n,
                len = methods.len() + 1,
                slot = slot
            )?;
            writeln!(out, "  %dcf{n} = load ptr, ptr %dcs{n}, align 8", n = n)?;

            // Build the argument list: `self` first, then the call's own args.
            let ret_s = llvm_type_complete(result_ty)?;
            let mut arg_s: Vec<String> = vec![format!("ptr {receiver}")];
            for a in args {
                let aty = emitted_types
                    .get(a)
                    .cloned()
                    .or_else(|| func.value_type(*a).and_then(|t| llvm_type_complete(t).ok()))
                    .unwrap_or_else(|| "ptr".to_owned());
                arg_s.push(format!("{} {}", aty, val(*a)));
            }
            if let Some((elem, len)) = scalar_array_parts(result_ty) {
                writeln!(out, "  %dcr{n} = call ptr %dcf{n}({})", arg_s.join(", "))?;
                return emit_received_array(out, result.0, &format!("%dcr{n}"), elem, len);
            }
            writeln!(
                out,
                "  %v{} = call {} %dcf{}({})",
                result.0,
                ret_s,
                n,
                arg_s.join(", ")
            )?;
        }
        IrInstr::TaskGroupNew { result } => {
            writeln!(out, "  %v{} = call ptr @iris_task_group_new()", result.0)?;
        }
        IrInstr::TaskGroupSpawn {
            group,
            body_fn,
            args,
        } => {
            let tramp_name = format!("{}_trampoline", body_fn);
            let pool_save = format!("%task_group_pool{}", gep_counter);
            *gep_counter += 1;
            writeln!(out, "  {} = call i64 @iris_async_pause_pool()", pool_save)?;
            let arg_ptr = if args.is_empty() {
                "null".to_owned()
            } else {
                let buffer = format!("%task_group_args{}", gep_counter);
                *gep_counter += 1;
                writeln!(out, "  call void @iris_set_alloc_site(i64 {instr_loc})")?;
                writeln!(
                    out,
                    "  {} = call ptr @iris_alloc_bytes(i64 {})",
                    buffer,
                    args.len() * 8
                )?;
                for (index, argument) in args.iter().enumerate() {
                    let slot = format!("%task_group_slot{}_{}", gep_counter, index);
                    writeln!(
                        out,
                        "  {} = getelementptr ptr, ptr {}, i64 {}",
                        slot, buffer, index
                    )?;
                    let argument_value = val(*argument);
                    let (boxed, did_alloc) = box_to_ptr_tracked(
                        out,
                        func,
                        *argument,
                        &argument_value,
                        func.value_type(*argument),
                        emitted_types.get(argument).map(|ty| ty.as_str()),
                        gep_counter,
                    )?;
                    if !did_alloc {
                        writeln!(out, "  call void @iris_retain(ptr {})", boxed)?;
                    }
                    writeln!(out, "  store ptr {}, ptr {}", boxed, slot)?;
                }
                buffer
            };
            writeln!(
                out,
                "  call void @iris_task_group_spawn(ptr {}, ptr @{}, ptr {})",
                val(*group),
                tramp_name,
                arg_ptr
            )?;
            writeln!(
                out,
                "  call void @iris_async_resume_pool(i64 {})",
                pool_save
            )?;
        }
        IrInstr::TaskGroupJoin { group } => {
            writeln!(
                out,
                "  call void @iris_task_group_join(ptr {})",
                val(*group)
            )?;
        }
        IrInstr::TaskGroupCancel { group } => {
            writeln!(
                out,
                "  call void @iris_task_group_cancel(ptr {})",
                val(*group)
            )?;
        }
        // Phase 104: BuiltinCall — unified dispatch for new builtins
        IrInstr::BuiltinCall {
            result,
            name,
            args,
            result_ty,
        } => {
            if name == "state_get" || name == "state_set" {
                return emit_state_builtin(
                    *result,
                    name,
                    args,
                    result_ty,
                    consts,
                    func,
                    emitted_types,
                    gep_counter,
                    out,
                );
            }
            if name.starts_with("async_") {
                return emit_async_builtin(
                    *result,
                    name,
                    args,
                    result_ty,
                    consts,
                    func,
                    emitted_types,
                    gep_counter,
                    out,
                );
            }
            let mut fn_name = format!("iris_{}", name);
            // Use each arg's emitted LLVM type so scalars (i64, double, i1) are
            // passed with the correct type instead of always "ptr".
            let mut arg_strs: Vec<String> = args
                .iter()
                .map(|a| {
                    let ty_s = emitted_types.get(a).map(|s| s.as_str()).unwrap_or("ptr");
                    format!("{} {}", ty_s, val(*a))
                })
                .collect();

            // `iris_select(int64_t n, ...)` takes the channel count first — a
            // variadic callee cannot discover its own argument count. Codegen
            // passed only the channels, so the first channel *pointer* was read
            // as `n`, giving an astronomically large count; `va_arg` then treated
            // the second channel as index 0 and returned the wrong index (0
            // instead of 1) while walking off the end of the argument list for
            // any longer select. Prepend the count.
            if name == "select" {
                arg_strs.insert(0, format!("i64 {}", args.len()));
            }
            if name == "par_map" {
                arg_strs.push(format!("ptr @{}", par_map_adapter_name(func, *result)));
            }

            // `iris_map_entries(IrisVal* map_val)` takes a *boxed* map and
            // unboxes it internally. Codegen passed the raw `IrisMap*`, so the
            // unbox read a tag that was never written:
            //
            //   iris: unbox_map type mismatch (tag=2078172688)
            //
            // The program then survived only because `--emit eval` fell back to
            // the interpreter. See known-issues #57.
            // Observe the actual container, not a temporary strong box. The
            // runtime boxes it only after a successful guarded upgrade.
            if name == "weak_ref" && !args.is_empty() {
                let ty = func.value_type(args[0]);
                match ty {
                    Some(
                        IrType::List(_)
                        | IrType::Map(..)
                        | IrType::Option(_)
                        | IrType::ResultType(..),
                    ) => {
                        fn_name = "iris_weak_ref_new".into();
                    }
                    Some(IrType::Scalar(_) | IrType::Str) => {
                        // Scalars and strings have value semantics. The handle
                        // owns this snapshot for exactly its own lifetime.
                        let boxed = box_to_ptr(
                            out,
                            func,
                            args[0],
                            &val(args[0]),
                            ty,
                            emitted_types.get(&args[0]).map(|s| s.as_str()),
                            gep_counter,
                        )?;
                        arg_strs[0] = format!("ptr {}", boxed);
                        fn_name = "iris_weak_ref_snapshot".into();
                    }
                    _ => {}
                }
            }

            // `iris_list_insert(list, index, IrisVal* value)` stores a *boxed*
            // value, as `push` does. The raw scalar was passed and then
            // dereferenced: every native `list_insert` was an access violation.
            if matches!(name.as_str(), "list_insert" | MAP_NOTE_KEY) && args.len() == 3 {
                let vty = func.value_type(args[2]);
                let boxed = box_to_ptr(
                    out,
                    func,
                    args[2],
                    &val(args[2]),
                    vty,
                    emitted_types.get(&args[2]).map(|s| s.as_str()),
                    gep_counter,
                )?;
                arg_strs[2] = format!("ptr {}", boxed);
            }

            let mut temp_boxes: Vec<String> = Vec::new();

            if name == "map_entries" && !args.is_empty() {
                *gep_counter += 1;
                let boxed = format!("%boxmap{}", gep_counter);
                writeln!(
                    out,
                    "  {} = call ptr @iris_box_map(ptr {})",
                    boxed,
                    val(args[0])
                )?;
                arg_strs[0] = format!("ptr {}", boxed);
                temp_boxes.push(boxed);
            }

            // `iris_ffi_call_i64(void* handle, const char* name,
            //                    int64_t* args, int nargs)` -- and its _f64,
            // _str and _void siblings -- take a *pointer to an array* of
            // arguments plus a count. The generic path above passed the
            // arguments flat, so the callee read the first user argument as the
            // `args` pointer and the second as `nargs`:
            //
            //   declare i64 @iris_ffi_call_i64(ptr, ptr, ptr, i32)
            //   call   i64 @iris_ffi_call_i64(i64 %h, ptr %n, i64 %pub, i64 %v)
            //
            // then dereferenced it. Every FFI call carrying arguments crashed
            // natively with an access violation, while the interpreter -- which
            // marshals properly -- returned the right answer. Found by calling
            // a real ROS 2 publisher: node and publisher creation take no
            // arguments and worked, and the first two-argument call segfaulted.
            // See known-issues #33.
            //
            // Third instance of this exact bug class in this function, after
            // `select` and `json_stringify`: a runtime signature that codegen
            // does not honour. The declarations are right there, a few hundred
            // lines below, and nothing checks a call against them.
            // Every runtime entry point with the shape
            // `(handle, name, int64_t* args, int nargs)` needs its trailing
            // arguments packed into an array.
            //
            // The first version of this fix listed only the `ffi_call_*`
            // names and missed `rust_call_*`, which are literally one-line
            // forwarders to them with the identical signature -- so
            // `rust_i64` and `rust_f64` still crashed. Matching on the shared
            // suffix covers the whole family instead of an enumeration that
            // has now been wrong twice.
            let takes_arg_array = matches!(
                name.as_str(),
                "ffi_call_i64"
                    | "ffi_call_f64"
                    | "ffi_call_str"
                    | "ffi_call_void"
                    | "ffi_call_args"
                    | "rust_call_i64"
                    | "rust_call_f64"
                    | "rust_call_void"
                    | "rust_call_str"
            );
            if takes_arg_array && args.len() >= 2 {
                let n = args.len() - 2;
                let slots = n.max(1);
                let arr = format!("%ffiargs{}", gep_counter);
                *gep_counter += 1;
                writeln!(out, "  {} = alloca [{} x i64], align 8", arr, slots)?;
                // C takes a `double` or `float` from another kind of register
                // than a whole number, so the runtime is told which they are.
                let mut reals = 0i64;
                for (i, a) in args.iter().skip(2).enumerate() {
                    let slot = format!("%ffislot{}_{}", gep_counter, i);
                    writeln!(
                        out,
                        "  {} = getelementptr inbounds [{} x i64], ptr {}, i32 0, i32 {}",
                        slot, slots, arr, i
                    )?;
                    // Every slot is an int64_t on the C side: the bits of a
                    // double, those of a float in the low half, or a pointer.
                    let aty = emitted_types.get(a).map(|t| t.as_str()).unwrap_or("i64");
                    let av = val(*a);
                    if (aty == "double" || aty == "float") && i < 12 {
                        reals |= 1 << i;
                    }
                    let as_i64 = if aty == "double" {
                        let tmp = format!("%ffibits{}_{}", gep_counter, i);
                        writeln!(out, "  {} = bitcast double {} to i64", tmp, av)?;
                        tmp
                    } else if aty == "float" {
                        let half = format!("%ffihalf{}_{}", gep_counter, i);
                        let tmp = format!("%ffibits{}_{}", gep_counter, i);
                        writeln!(out, "  {} = bitcast float {} to i32", half, av)?;
                        writeln!(out, "  {} = zext i32 {} to i64", tmp, half)?;
                        tmp
                    } else if aty == "ptr" {
                        let tmp = format!("%ffiptr{}_{}", gep_counter, i);
                        writeln!(out, "  {} = ptrtoint ptr {} to i64", tmp, av)?;
                        tmp
                    } else if aty == "i1" {
                        let tmp = format!("%ffibool{}_{}", gep_counter, i);
                        writeln!(out, "  {} = zext i1 {} to i64", tmp, av)?;
                        tmp
                    } else if aty != "i64" {
                        let tmp = format!("%ffiint{}_{}", gep_counter, i);
                        writeln!(out, "  {} = sext {} {} to i64", tmp, aty, av)?;
                        tmp
                    } else {
                        av.clone()
                    };
                    writeln!(out, "  store i64 {}, ptr {}, align 8", as_i64, slot)?;
                }
                *gep_counter += 1;
                arg_strs.truncate(2);
                arg_strs.push(format!("ptr {}", arr));
                arg_strs.push(format!("i32 {}", n));
                if reals != 0 {
                    let kind = name.rsplit('_').next();
                    let gives = kind
                        .filter(|kind| matches!(*kind, "f64" | "str" | "void"))
                        .unwrap_or("i64");
                    fn_name = format!("iris_ffi_call_reals_{gives}");
                    arg_strs.push(format!("i64 {reals}"));
                }
            }

            // `iris_json_stringify(IrisVal*)` takes a *boxed* value, but the
            // generic path above passes each argument in its own emitted form —
            // for a `str` that is the raw `char*` of the string constant. The C
            // side then read those bytes as an IrisVal header, got a garbage tag
            // and returned the literal string "null" for every input.
            if name == "json_stringify" {
                arg_strs.clear();
                for a in args {
                    let av = val(*a);
                    let aty = func.value_type(*a);
                    // A record needs building into the runtime's struct shape
                    // first; `box_to_ptr` would pass the raw struct pointer
                    // through as "already a ptr". See known-issues #61.
                    if let Some(IrType::Struct {
                        name: sn,
                        fields: sf,
                    }) = inferred_value_type(func, *a, aty).as_ref()
                    {
                        let boxed = box_struct_value(out, sn, sf, &av, gep_counter)?;
                        temp_boxes.push(boxed.clone());
                        arg_strs.push(format!("ptr {}", boxed));
                        continue;
                    }
                    let (boxed, did_alloc) = box_to_ptr_tracked(
                        out,
                        func,
                        *a,
                        &av,
                        aty,
                        emitted_types.get(a).map(|s| s.as_str()),
                        gep_counter,
                    )?;
                    if did_alloc {
                        temp_boxes.push(boxed.clone());
                    }
                    arg_strs.push(format!("ptr {}", boxed));
                }
            }
            // Determine LLVM return type from result_ty
            // Bool builtins are declared as returning i32 (C int) — call as i32
            // then truncate to i1 for IRIS-level boolean usage.
            let is_bool = matches!(result_ty, IrType::Scalar(DType::Bool));
            let ret_llvm = match result_ty {
                IrType::Scalar(DType::I64) => "i64",
                IrType::Scalar(DType::F64) => "double",
                IrType::Scalar(DType::Bool) => "i32",
                _ => "ptr", // str, list, map, infer → ptr
            };
            if is_bool {
                writeln!(
                    out,
                    "  %v{}_raw = call {} @{}({})",
                    result.0,
                    ret_llvm,
                    fn_name,
                    arg_strs.join(", ")
                )?;
                writeln!(out, "  %v{} = trunc i32 %v{}_raw to i1", result.0, result.0)?;
            } else if name == "map_entries" {
                // `iris_map_entries` returns a *boxed* list, but the IR type is
                // `list<...>` and every consumer (`list_len`, `list_get`)
                // expects the raw `IrisList*`. Unbox it and release the wrapper box.
                writeln!(
                    out,
                    "  %v{}_boxed = call {} @{}({})",
                    result.0,
                    ret_llvm,
                    fn_name,
                    arg_strs.join(", ")
                )?;
                writeln!(
                    out,
                    "  %v{} = call ptr @iris_unbox_pop_ptr(ptr %v{}_boxed, i32 2)",
                    result.0, result.0
                )?;
            } else if fn_name == "iris_select" {
                writeln!(
                    out,
                    "  %v{} = call i64 (i64, ...) @iris_select({})",
                    result.0,
                    arg_strs.join(", ")
                )?;
            } else {
                writeln!(
                    out,
                    "  %v{} = call {} @{}({})",
                    result.0,
                    ret_llvm,
                    fn_name,
                    arg_strs.join(", ")
                )?;
            }
            for tb in temp_boxes {
                writeln!(out, "  call void @iris_drop_box(ptr {})", tb)?;
            }
        }
        IrInstr::PushHandler { arms } => {
            // Push each arm onto the runtime handler stack.
            for arm in arms {
                let name_idx = str_table[&arm.effect_name];
                let closure = arm.closure.map_or("null".to_owned(), val);
                writeln!(
                    out,
                    "  call void @iris_push_handler_arm(ptr @.str.{name_idx}, ptr @{}{HANDLER_ADAPTER_SUFFIX}, i32 {}, ptr {closure})",
                    arm.func_name,
                    i32::from(arm.has_resume)
                )?;
            }
            writeln!(out, "  call void @iris_push_handler_frame()")?;
        }
        IrInstr::PopHandler { .. } => {
            writeln!(out, "  call void @iris_pop_handler()")?;
        }
        IrInstr::ResumeCont {
            cont,
            value,
            result,
        } => {
            // Widen the value to the runtime's i64 carrier according to its
            // type. Deciding by name -- every `%v` treated as a pointer -- made
            // `k(v * 2)` emit `ptrtoint ptr %v3` for an i64 and fail (#144).
            let val_ty = func
                .value_type(*value)
                .and_then(|t| llvm_type_complete(t).ok());
            let raw_v = val(*value);
            let mut widen = |op: &str, from: &str| -> Result<String, std::fmt::Error> {
                *gep_counter += 1;
                let tmp = format!("%_res_i64_{}", gep_counter);
                writeln!(out, "  {} = {} {} {} to i64", tmp, op, from, raw_v)?;
                Ok(tmp)
            };
            let val_i64 = match val_ty.as_deref() {
                Some("i64") => raw_v.clone(),
                Some("double") => widen("bitcast", "double")?,
                Some("float") => {
                    *gep_counter += 1;
                    let bits = format!("%_res_bits_{}", gep_counter);
                    writeln!(out, "  {} = bitcast float {} to i32", bits, raw_v)?;
                    *gep_counter += 1;
                    let tmp = format!("%_res_i64_{}", gep_counter);
                    writeln!(out, "  {} = zext i32 {} to i64", tmp, bits)?;
                    tmp
                }
                Some("i1") => widen("zext", "i1")?,
                Some(t @ ("i8" | "i16" | "i32")) => widen("sext", t)?,
                Some(_) => widen("ptrtoint", "ptr")?,
                None if raw_v.starts_with("%v") || raw_v.starts_with('@') => {
                    widen("ptrtoint", "ptr")?
                }
                None => raw_v.clone(),
            };
            writeln!(
                out,
                "  call void @iris_resume_cont(ptr {}, i64 {})",
                val(*cont),
                val_i64
            )?;
            // The handler should return immediately after resume.
            // Store the value as the result so the handler can return it.
            let res_ty = func
                .value_type(*result)
                .ok_or_else(|| CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!("ResumeCont result v{} has no type", result.0),
                })?;
            let llvm_ret = llvm_type_complete(res_ty)?;
            // Coerce the value to the proper type if needed
            write!(out, "  {} = ", val(*result))?;
            if llvm_ret == "i64" {
                // Already the carrier width. `trunc i64 %x to i64` is rejected
                // by LLVM as an invalid cast, and this path is reached whenever
                // a handler *uses* its parameter: handler bindings carry no
                // declared type, so they default to i64 (known-issues #31) and
                // land here. `test_resume_handler.iris` passed natively only
                // because its handler ignores its argument.
                writeln!(out, "add i64 {}, 0", val_i64)?;
            } else if llvm_ret.starts_with('i') && llvm_ret != "i1" {
                writeln!(out, "trunc i64 {} to {}", val_i64, llvm_ret)?;
            } else if llvm_ret == "ptr" {
                writeln!(out, "inttoptr i64 {} to ptr", val_i64)?;
            } else if llvm_ret == "double" {
                writeln!(out, "bitcast i64 {} to double", val_i64)?;
            } else if llvm_ret == "float" {
                writeln!(out, "bitcast i64 {} to float", val_i64)?;
            } else if llvm_ret == "i1" {
                writeln!(out, "trunc i64 {} to i1", val_i64)?;
            } else {
                writeln!(out, "inttoptr i64 {} to ptr", val_i64)?;
            }
        }
    }
    Ok(())
}

fn has_effect_handler(module: &IrModule, name: &str) -> bool {
    module.functions().iter().any(|f| {
        f.blocks().iter().any(|b| {
            b.instrs.iter().any(|i| match i {
                IrInstr::PushHandler { arms } => arms.iter().any(|a| a.effect_name == name),
                _ => false,
            })
        })
    })
}

/// Suffix of the adapter the runtime calls in place of a handler, or of the
/// operation itself.
const HANDLER_ADAPTER_SUFFIX: &str = "__abi";

/// Emits the functions `iris_effect_dispatch_or_call` calls: one for each
/// handler, `i64 (ptr cont, ptr args, ptr closure)`, and one for each operation
/// they name, `i64 (ptr args)`. `args` holds the arguments as 64-bit carriers;
/// `closure` is null for an arm that captured nothing. An adapter
/// converts each to the declared type, and the result back: an `f64` travels
/// in another register than an `i64`, so a plain cast of the function reads
/// whatever that register holds.
fn emit_handler_adapters(module: &IrModule, out: &mut String) -> Result<(), CodegenError> {
    let mut arms: Vec<(&str, &str, bool)> = module
        .functions()
        .iter()
        .flat_map(|f| f.blocks())
        .flat_map(|b| &b.instrs)
        .filter_map(|i| match i {
            IrInstr::PushHandler { arms } => Some(arms),
            _ => None,
        })
        .flatten()
        .map(|arm| {
            let captures = arm.closure.is_some();
            (arm.effect_name.as_str(), arm.func_name.as_str(), captures)
        })
        .collect();
    arms.sort_unstable();
    arms.dedup();
    let mut operations: Vec<&str> = Vec::new();
    for (operation, handler, captures) in arms {
        if !operations.contains(&operation) {
            operations.push(operation);
        }
        if let Some(handler) = module.function_by_name(handler) {
            let passed = handler.params.len() - usize::from(captures);
            let params: Vec<&IrType> = (handler.params[..passed].iter().skip(1))
                .map(|p| &p.ty)
                .collect();
            let ret = llvm_type_complete(&handler.return_ty)?;
            let kind = Adapted::Handler { captures };
            emit_carrier_adapter(&handler.name, kind, &params, &ret, out)?;
        }
    }
    for ext in &module.extern_fns {
        if operations.contains(&ext.name.as_str()) {
            let ret = llvm_extern_ret_type(&ext.ret_ty)?;
            let params: Vec<&IrType> = ext.param_types.iter().collect();
            emit_carrier_adapter(&ext.name, Adapted::Operation, &params, &ret, out)?;
        }
    }
    Ok(())
}

/// What an adapter calls.
enum Adapted {
    /// An arm: it gets the continuation first, and its closure last.
    Handler {
        captures: bool,
    },
    Operation,
}

/// The adapter of the function `name`, which takes `params` and returns the
/// LLVM type `ret`.
fn emit_carrier_adapter(
    name: &str,
    kind: Adapted,
    params: &[&IrType],
    ret: &str,
    out: &mut String,
) -> Result<(), CodegenError> {
    let takes = match kind {
        Adapted::Handler { .. } => "ptr %cont, ptr %args, ptr %closure",
        Adapted::Operation => "ptr %args",
    };
    writeln!(
        out,
        "define internal i64 @{name}{HANDLER_ADAPTER_SUFFIX}({takes}) {{\nentry:"
    )?;
    let mut call_args: Vec<String> = Vec::new();
    if matches!(kind, Adapted::Handler { .. }) {
        call_args.push("ptr %cont".to_owned());
    }
    for (i, param) in params.iter().enumerate() {
        let ty = llvm_type_complete(param).unwrap_or_else(|_| "ptr".to_owned());
        writeln!(out, "  %at{i} = getelementptr i64, ptr %args, i64 {i}")?;
        writeln!(out, "  %a{i} = load i64, ptr %at{i}")?;
        match ty.as_str() {
            "i64" => {
                call_args.push(format!("i64 %a{i}"));
                continue;
            }
            "double" => writeln!(out, "  %p{i} = bitcast i64 %a{i} to double")?,
            "float" => {
                writeln!(out, "  %b{i} = trunc i64 %a{i} to i32")?;
                writeln!(out, "  %p{i} = bitcast i32 %b{i} to float")?;
            }
            "i1" | "i8" | "i16" | "i32" => writeln!(out, "  %p{i} = trunc i64 %a{i} to {ty}")?,
            _ => writeln!(out, "  %p{i} = inttoptr i64 %a{i} to ptr")?,
        }
        call_args.push(format!("{ty} %p{i}"));
    }
    if matches!(kind, Adapted::Handler { captures: true }) {
        call_args.push("ptr %closure".to_owned());
    }
    let call = format!("call {ret} @{name}({})", call_args.join(", "));
    match ret {
        "void" => writeln!(out, "  {call}\n  ret i64 0")?,
        "i64" => writeln!(out, "  %r = {call}\n  ret i64 %r")?,
        _ => {
            writeln!(out, "  %r = {call}")?;
            match ret {
                "double" => writeln!(out, "  %w = bitcast double %r to i64")?,
                "float" => {
                    writeln!(out, "  %rb = bitcast float %r to i32")?;
                    writeln!(out, "  %w = zext i32 %rb to i64")?;
                }
                "i1" | "i8" | "i16" | "i32" => writeln!(out, "  %w = zext {ret} %r to i64")?,
                _ => writeln!(out, "  %w = ptrtoint ptr %r to i64")?,
            }
            writeln!(out, "  ret i64 %w")?;
        }
    }
    writeln!(out, "}}\n")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Complete LLVM type mapping — includes proper struct, array, and scalar types.
/// Emits a field-by-field equality test for two record pointers, returning the
/// name of the resulting `i1`.
///
/// Records are `ptr` in LLVM, so there is no single instruction that compares
/// them. Before this existed, `==` on two records fell into the string path and
/// `strcmp`-ed the raw struct bytes, which reported records with *different*
/// contents as equal. Comparing the pointers instead would be no better: two
/// separately built records with identical fields would compare unequal, and
/// the interpreter compares by value.
///
/// Scalar fields compare with `icmp`/`fcmp`, `str` fields with `iris_str_eq`,
/// and nested records recurse. Anything else is refused rather than guessed at
/// -- a wrong answer here is invisible, so an explicit error is worth more than
/// coverage. See known-issues #26.
fn emit_struct_eq(
    ty: &IrType,
    lhs_ptr: &str,
    rhs_ptr: &str,
    gep_counter: &mut u32,
    out: &mut String,
) -> Result<String, CodegenError> {
    let (name, fields) = match ty {
        IrType::Struct { name, fields } => (name, fields),
        other => {
            return Err(CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!("structural equality is not supported for {:?}", other),
            })
        }
    };

    if fields.is_empty() {
        // No fields to disagree on.
        let id = *gep_counter;
        *gep_counter += 1;
        writeln!(out, "  %seq{} = and i1 true, true", id)?;
        return Ok(format!("%seq{}", id));
    }

    let mut acc: Option<String> = None;
    for (idx, (fname, fty)) in fields.iter().enumerate() {
        let id = *gep_counter;
        *gep_counter += 1;
        let lgep = format!("%seq_l{}", id);
        let rgep = format!("%seq_r{}", id);
        writeln!(
            out,
            "  {} = getelementptr inbounds %{}, ptr {}, i32 0, i32 {}",
            lgep, name, lhs_ptr, idx
        )?;
        writeln!(
            out,
            "  {} = getelementptr inbounds %{}, ptr {}, i32 0, i32 {}",
            rgep, name, rhs_ptr, idx
        )?;
        let fty_s = llvm_type_complete(fty)?;
        let lval = format!("%seq_lv{}", id);
        let rval = format!("%seq_rv{}", id);
        writeln!(out, "  {} = load {}, ptr {}, align 8", lval, fty_s, lgep)?;
        writeln!(out, "  {} = load {}, ptr {}, align 8", rval, fty_s, rgep)?;

        let cmp = format!("%seq_c{}", id);
        match fty {
            IrType::Scalar(DType::F32) | IrType::Scalar(DType::F64) => {
                writeln!(out, "  {} = fcmp oeq {} {}, {}", cmp, fty_s, lval, rval)?;
            }
            IrType::Scalar(_) => {
                writeln!(out, "  {} = icmp eq {} {}, {}", cmp, fty_s, lval, rval)?;
            }
            IrType::Str => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_str_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            IrType::Struct { .. } => {
                let inner = emit_struct_eq(fty, &lval, &rval, gep_counter, out)?;
                writeln!(out, "  {} = and i1 {}, true", cmp, inner)?;
            }
            IrType::List(_) => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_list_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            IrType::Map(_, _) => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_map_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            IrType::Option(_) => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_option_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            IrType::ResultType(_, _) => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_result_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            IrType::Enum { .. } => {
                writeln!(
                    out,
                    "  {} = call i1 @iris_enum_eq(ptr {}, ptr {})",
                    cmp, lval, rval
                )?;
            }
            other => {
                return Err(CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: format!(
                        "`==` on record `{}` is not supported: field `{}` has type {:?}, \
                         which has no structural comparison. Compare the fields directly.",
                        name, fname, other
                    ),
                })
            }
        }

        acc = Some(match acc {
            None => cmp,
            Some(prev) => {
                let aid = *gep_counter;
                *gep_counter += 1;
                writeln!(out, "  %seq_a{} = and i1 {}, {}", aid, prev, cmp)?;
                format!("%seq_a{}", aid)
            }
        });
    }
    Ok(acc.expect("at least one field"))
}

/// Instructions that emit `unreachable` as their block's terminator.
///
/// Anything listed here ends the block: no further instruction may be emitted
/// after it, and the block cannot be a phi predecessor. Two such instructions
/// exist, and keeping them in one predicate is deliberate -- when only `Panic`
/// was handled, `ProcessExit` produced blocks with two terminators that crashed
/// clang without a diagnostic.
pub(super) fn ends_block_with_unreachable(instr: &IrInstr) -> bool {
    instr.ends_program()
}

fn llvm_extern_ret_type(ty: &IrType) -> Result<String, CodegenError> {
    if matches!(ty, IrType::Tuple(elems) if elems.is_empty())
        || matches!(ty, IrType::Struct { fields, .. } if fields.is_empty())
    {
        Ok("void".to_owned())
    } else {
        Ok(llvm_type_complete(ty).unwrap_or_else(|_| "ptr".to_owned()))
    }
}

pub fn llvm_type_complete(ty: &IrType) -> Result<String, CodegenError> {
    match ty {
        // A tape handle is a pointer into the runtime's tape. This is what lets
        // a taped value cross a block boundary and still satisfy the `ptr`
        // requirement at `backward`/`grad` (known-issues #49).
        IrType::TapeRef => Ok("ptr".to_owned()),
        IrType::ConstInt(_) => Ok("i64".to_owned()),
        IrType::Infer => Ok("ptr".to_owned()),
        IrType::Scalar(DType::F32) => Ok("float".to_owned()),
        IrType::Scalar(DType::F64) => Ok("double".to_owned()),
        IrType::Scalar(DType::I32) => Ok("i32".to_owned()),
        IrType::Scalar(DType::I64) => Ok("i64".to_owned()),
        IrType::Scalar(DType::Bool) => Ok("i1".to_owned()),
        IrType::Scalar(DType::U8) => Ok("i8".to_owned()),
        IrType::Scalar(DType::I8) => Ok("i8".to_owned()),
        IrType::Scalar(DType::U32) => Ok("i32".to_owned()),
        IrType::Scalar(DType::U64) => Ok("i64".to_owned()),
        IrType::Scalar(DType::USize) => Ok("i64".to_owned()),
        // Named struct → pointer to named struct type.
        IrType::Struct { .. } => Ok("ptr".to_owned()), // pass by pointer
        // Enum -> ptr (heap-allocated variant)
        IrType::Enum { .. } => Ok("ptr".to_owned()),
        // Fixed scalar arrays → LLVM array type (via pointer for args).
        IrType::Array { .. } => Ok("ptr".to_owned()), // arrays passed as ptr to [N x T]
        // Slices → fat pointer { data_ptr, len } passed by ptr
        IrType::Slice { .. } => Ok("ptr".to_owned()),
        IrType::Tuple(_) => Ok("ptr".to_owned()),
        IrType::Str => Ok("ptr".to_owned()),
        IrType::Tensor { .. } => Ok("ptr".to_owned()),
        IrType::Option(_) | IrType::ResultType(_, _) => Ok("ptr".to_owned()),
        IrType::Chan(_)
        | IrType::Task(_)
        | IrType::Atomic(_)
        | IrType::Mutex(_)
        | IrType::Grad(_)
        | IrType::Sparse(_) => Ok("ptr".to_owned()),
        IrType::List(_) | IrType::Map(_, _) => Ok("ptr".to_owned()),
        IrType::Fn { .. } => Ok("ptr".to_owned()), // function pointer
        IrType::TaskGroup => Ok("ptr".to_owned()),
        IrType::WeakRef(_) => Ok("ptr".to_owned()),
        IrType::MutRef(_) => Ok("ptr".to_owned()),
        IrType::TraitObject { .. } => Ok("ptr".to_owned()),
        IrType::TypeParam(name) => Err(crate::error::CodegenError::Unsupported {
            backend: "llvm".to_owned(),
            detail: format!("unmonomorphized type parameter '{name}'"),
        }),
        IrType::HktApp { ctor, .. } => Err(crate::error::CodegenError::Unsupported {
            backend: "llvm".to_owned(),
            detail: format!("unmonomorphized HKT type application '{ctor}<...>'"),
        }),
    }
}

fn is_scalar_type(ty: &IrType) -> bool {
    matches!(ty, IrType::Scalar(_))
}

/// Extract the primary result ValueId from an instruction (if any).
pub(super) fn instr_result_id(instr: &IrInstr) -> Option<ValueId> {
    instr.result()
}

pub(super) fn inferred_value_type(
    func: &IrFunction,
    value_id: ValueId,
    value_ty: Option<&IrType>,
) -> Option<IrType> {
    if let Some(ty) = value_ty.or_else(|| func.value_type(value_id)) {
        return Some(ty.clone());
    }

    for block in func.blocks() {
        for instr in &block.instrs {
            if instr_result_id(instr) != Some(value_id) {
                continue;
            }
            return match instr {
                IrInstr::Call {
                    result_ty: Some(ty),
                    ..
                }
                | IrInstr::CallClosure { result_ty: ty, .. }
                | IrInstr::GetField { result_ty: ty, .. }
                | IrInstr::GetElement { result_ty: ty, .. }
                | IrInstr::OptionUnwrap { result_ty: ty, .. }
                | IrInstr::ResultUnwrap { result_ty: ty, .. }
                | IrInstr::ResultUnwrapErr { result_ty: ty, .. }
                | IrInstr::AtomicLoad { result_ty: ty, .. }
                | IrInstr::CellLoad { result_ty: ty, .. }
                | IrInstr::MutexLock { result_ty: ty, .. }
                | IrInstr::MakeStruct { result_ty: ty, .. }
                | IrInstr::MakeVariant { result_ty: ty, .. }
                | IrInstr::ExtractVariantField { result_ty: ty, .. }
                | IrInstr::MakeTuple { result_ty: ty, .. }
                | IrInstr::MakeClosure { result_ty: ty, .. }
                | IrInstr::MakeSome { result_ty: ty, .. }
                | IrInstr::MakeNone { result_ty: ty, .. }
                | IrInstr::MakeOk { result_ty: ty, .. }
                | IrInstr::MakeErr { result_ty: ty, .. }
                | IrInstr::MakeGrad { ty, .. }
                | IrInstr::GradValue { ty, .. }
                | IrInstr::GradTangent { ty, .. }
                | IrInstr::Sparsify { ty, .. }
                | IrInstr::Densify { ty, .. }
                | IrInstr::CallExtern { ret_ty: ty, .. } => Some(ty.clone()),
                IrInstr::AllocArray { elem_ty, size, .. } => Some(IrType::Array {
                    elem: Box::new(elem_ty.clone()),
                    len: *size,
                }),
                IrInstr::CellNew { elem_ty, .. } => Some(IrType::MutRef(Box::new(elem_ty.clone()))),
                // Carries no type field: an element count is always i64.
                IrInstr::SparseNnz { .. } => Some(IrType::Scalar(DType::I64)),
                IrInstr::ListNew { elem_ty, .. } => Some(IrType::List(Box::new(elem_ty.clone()))),
                IrInstr::ListGet { elem_ty, .. } | IrInstr::ListPop { elem_ty, .. } => {
                    Some(elem_ty.clone())
                }
                IrInstr::MapNew { key_ty, val_ty, .. } => Some(IrType::Map(
                    Box::new(key_ty.clone()),
                    Box::new(val_ty.clone()),
                )),
                IrInstr::MapGet { val_ty, .. } => Some(val_ty.clone()),
                IrInstr::MapKeys { map, .. } => {
                    inferred_value_type(func, *map, func.value_type(*map)).and_then(|ty| match ty {
                        IrType::Map(key_ty, _) => Some(IrType::List(key_ty)),
                        _ => None,
                    })
                }
                IrInstr::MapValues { map, .. } => {
                    inferred_value_type(func, *map, func.value_type(*map)).and_then(|ty| match ty {
                        IrType::Map(_, val_ty) => Some(IrType::List(val_ty)),
                        _ => None,
                    })
                }
                IrInstr::ListConcat { lhs, .. } | IrInstr::ListSlice { list: lhs, .. } => {
                    inferred_value_type(func, *lhs, func.value_type(*lhs))
                }
                IrInstr::ConstStr { .. }
                | IrInstr::StrConcat { .. }
                | IrInstr::StrToUpper { .. }
                | IrInstr::StrToLower { .. }
                | IrInstr::StrTrim { .. }
                | IrInstr::StrRepeat { .. }
                | IrInstr::StrSlice { .. }
                | IrInstr::StrReplace { .. }
                | IrInstr::ValueToStr { .. }
                | IrInstr::ReadLine { .. } => Some(IrType::Str),
                IrInstr::ProcessArgs { .. } => Some(IrType::List(Box::new(IrType::Str))),
                IrInstr::EnvVar { .. } => Some(IrType::Option(Box::new(IrType::Str))),
                _ => None,
            };
        }
    }

    None
}

/// Return the bit width of an LLVM integer type string (e.g. "i64" → 64).
pub(super) fn bit_width(ty: &str) -> u32 {
    match ty {
        "i1" => 1,
        "i8" => 8,
        "i16" => 16,
        "i32" => 32,
        "i64" => 64,
        _ => 64, // fallback
    }
}

fn ety_align(ty: &IrType) -> usize {
    match ty {
        IrType::Scalar(DType::F64) | IrType::Scalar(DType::I64) => 8,
        IrType::Scalar(DType::F32) | IrType::Scalar(DType::I32) => 4,
        IrType::Scalar(DType::Bool) => 1,
        _ => 8,
    }
}

/// Look up the size of an AllocArray for a given result ValueId.
fn find_alloc_size(func: &IrFunction, array_id: ValueId) -> Option<usize> {
    fn resolve(func: &IrFunction, id: ValueId, seen: &mut HashSet<ValueId>) -> Option<usize> {
        if !seen.insert(id) {
            return None;
        }
        for block in func.blocks() {
            for instr in &block.instrs {
                match instr {
                    IrInstr::AllocArray { result, size, .. } if *result == id => {
                        return Some(*size)
                    }
                    IrInstr::GetField {
                        result,
                        base,
                        field_index,
                        ..
                    } if *result == id => {
                        for source_block in func.blocks() {
                            for source in &source_block.instrs {
                                if let IrInstr::MakeStruct { result, fields, .. } = source {
                                    if result == base {
                                        if let Some(value) = fields.get(*field_index) {
                                            if let Some(size) = resolve(func, *value, seen) {
                                                return Some(size);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(IrType::Array { len, .. }) = inferred_value_type(func, id, None) {
            return Some(len);
        }
        None
    }
    resolve(func, array_id, &mut HashSet::new())
}

/// Returns whether an instruction has side effects.
fn is_side_effecting(instr: &IrInstr) -> bool {
    matches!(
        instr,
        IrInstr::Print { .. }
            | IrInstr::Panic { .. }
            | IrInstr::ReadLine { .. }
            | IrInstr::ReadI64 { .. }
            | IrInstr::ReadF64 { .. }
            | IrInstr::Store { .. }
            | IrInstr::ArrayStore { .. }
            | IrInstr::AtomicStore { .. }
            | IrInstr::AtomicAdd { .. }
            | IrInstr::CellNew { .. }
            | IrInstr::CellStore { .. }
            | IrInstr::MutexLock { .. }
            | IrInstr::MutexUnlock { .. }
            | IrInstr::ChanSend { .. }
            | IrInstr::ListPush { .. }
            | IrInstr::ListSet { .. }
            | IrInstr::ListPop { .. }
            | IrInstr::ListSort { .. }
            | IrInstr::MapSet { .. }
            | IrInstr::MapRemove { .. }
            | IrInstr::Spawn { .. }
            | IrInstr::ParFor { .. }
            | IrInstr::Barrier
            | IrInstr::FileWriteAll { .. }
            | IrInstr::DbExec { .. }
            | IrInstr::DbClose { .. }
            | IrInstr::ProcessExit { .. }
    )
}

/// Debug builds: ask `debug_info` to describe `value` as the source variable
/// `name` from this point on. Only types a debugger can render are described:
/// scalars and `str` (a NUL-terminated char pointer).
fn emit_debug_var_marker(
    out: &mut String,
    func: &IrFunction,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    scalar_arrays: &HashSet<ValueId>,
    value: ValueId,
    name: &str,
) -> Result<(), CodegenError> {
    let ir_ty = inferred_value_type(func, value, func.value_type(value));
    let llvm_ty = match emitted_types.get(&value) {
        Some(ty) => ty.clone(),
        None => match ir_ty.as_ref().map(llvm_type_complete) {
            Some(Ok(ty)) => ty,
            _ => return Ok(()),
        },
    };
    let debug_ty = match ir_ty {
        Some(IrType::Array { elem, .. }) if !scalar_arrays.contains(&value) => {
            Some(IrType::List(elem))
        }
        other => other,
    };
    let kind = match (debug_ty.as_ref(), llvm_ty.as_str()) {
        (Some(IrType::Str), "ptr") => "str",
        (_, "ptr") => "ptr",
        (Some(IrType::Scalar(DType::U64)), "i64") => "u64",
        (Some(IrType::Scalar(DType::USize)), "i64") => "usize",
        (_, "i64") => "i64",
        (Some(IrType::Scalar(DType::U32)), "i32") => "u32",
        (_, "i32") => "i32",
        (Some(IrType::Scalar(DType::U8)), "i8") => "u8",
        (_, "i8") => "i8",
        (_, "double") => "f64",
        (_, "float") => "f32",
        (_, "i1") => "bool",
        _ => return Ok(()),
    };
    let operand = llvm_val(value, consts, func);
    if let Some(enc) = debug_ty
        .as_ref()
        .and_then(crate::codegen::debug_info::encode_ir_type)
    {
        writeln!(
            out,
            "  {DEBUG_VAR_MARKER}{name}\t{kind}\t{llvm_ty}\t{operand}\t{enc}"
        )?;
    } else {
        writeln!(
            out,
            "  {DEBUG_VAR_MARKER}{name}\t{kind}\t{llvm_ty}\t{operand}"
        )?;
    }
    Ok(())
}

/// Program state variable `name` lives in the global `@__iris_state_<name>`.
pub const STATE_GLOBAL_PREFIX: &str = "__iris_state_";

/// `state_get(name)` loads the variable's global; `state_set(name, value)`
/// stores it. A GC-tracked value (string, list, map, ...) is retained by the
/// state and the value it replaces is released; records, tuples and closures
/// are never freed, so they are stored as they are.
#[allow(clippy::too_many_arguments)]
fn emit_state_builtin(
    result: ValueId,
    name: &str,
    args: &[ValueId],
    result_ty: &IrType,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    counter: &mut u32,
    out: &mut String,
) -> Result<(), CodegenError> {
    let var = args
        .first()
        .and_then(|operand| const_str_literal(func, *operand))
        .ok_or_else(|| CodegenError::Unsupported {
            backend: "llvm".into(),
            detail: format!("{name} needs a constant state variable name"),
        })?;
    let global = format!("@{STATE_GLOBAL_PREFIX}{var}");
    let r = result.0;
    if name == "state_get" {
        if let Some((elem, len)) = scalar_array_parts(result_ty) {
            if ARRAY_VIEWS.with(|v| v.borrow().contains(&result)) {
                writeln!(out, "  %v{r} = getelementptr i8, ptr {global}, i64 0")?;
            } else {
                emit_array_result(out, r, &global, elem, len)?;
            }
            return Ok(());
        }
        let ty = emitted_types
            .get(&result)
            .cloned()
            .unwrap_or_else(|| llvm_type_complete(result_ty).unwrap_or_else(|_| "i64".to_owned()));
        match shared_number(&ty) {
            Some((held, align)) if held == ty => writeln!(
                out,
                "  %v{r} = load atomic {ty}, ptr {global} monotonic, align {align}"
            )?,
            Some((held, align)) => {
                writeln!(
                    out,
                    "  %v{r}.held = load atomic {held}, ptr {global} monotonic, align {align}"
                )?;
                writeln!(out, "  %v{r} = trunc {held} %v{r}.held to {ty}")?;
            }
            None => writeln!(out, "  %v{r} = load {ty}, ptr {global}")?,
        }
        return Ok(());
    }
    let value = *args.get(1).ok_or_else(|| CodegenError::Unsupported {
        backend: "llvm".into(),
        detail: "state_set needs a value".into(),
    })?;
    let value_ty = func
        .value_type(value)
        .cloned()
        .unwrap_or(IrType::Scalar(DType::I64));
    if let Some((elem, len)) = scalar_array_parts(&value_ty) {
        // An element written in place is there already.
        if !ARRAY_VIEWS.with(|v| v.borrow().contains(&value)) {
            emit_array_copy(out, &global, &llvm_val(value, consts, func), elem, len)?;
        }
        writeln!(out, "  %v{r} = add i64 0, 0")?;
        return Ok(());
    }
    let llvm_ty = llvm_type_complete(&value_ty)?;
    let stored = coerce_to_type(value, &llvm_ty, consts, func, emitted_types, counter, out)?;
    match runtime_rc_kind_for_type(&value_ty) {
        Some(kind) => {
            *counter += 1;
            let old = format!("%state_old{}", counter);
            writeln!(
                out,
                "  call void @iris_retain_kind(ptr {stored}, i32 {kind})"
            )?;
            writeln!(out, "  {old} = load ptr, ptr {global}")?;
            writeln!(out, "  store ptr {stored}, ptr {global}")?;
            writeln!(out, "  call void @iris_release_kind(ptr {old}, i32 {kind})")?;
        }
        _ => match shared_number(&llvm_ty) {
            Some((held, align)) if held == llvm_ty => writeln!(
                out,
                "  store atomic {llvm_ty} {stored}, ptr {global} monotonic, align {align}"
            )?,
            Some((held, align)) => {
                writeln!(out, "  %v{r}.held = zext {llvm_ty} {stored} to {held}")?;
                writeln!(
                    out,
                    "  store atomic {held} %v{r}.held, ptr {global} monotonic, align {align}"
                )?;
            }
            None => writeln!(out, "  store {llvm_ty} {stored}, ptr {global}")?,
        },
    }
    writeln!(out, "  %v{r} = add i64 0, 0")?;
    Ok(())
}

/// How a number of type `ty` that several threads use is held in memory: the
/// type and its alignment. `None` where one thread uses it.
fn shared_number(ty: &str) -> Option<(&str, u32)> {
    if !STATE_IS_SHARED.get() {
        return None;
    }
    Some(match ty {
        "i1" => ("i8", 1),
        "i8" => ("i8", 1),
        "i16" | "half" | "bfloat" => (ty, 2),
        "i32" | "float" => (ty, 4),
        "i64" | "double" => (ty, 8),
        _ => return None,
    })
}

/// How a value of `ty` travels through a task frame slot or task result.
enum AsyncCarrier {
    /// Boxed by the runtime's box helpers; the slot owns the box.
    Boxed(IrType),
    /// A pointer the program's own retain/release (or arena) manages.
    Raw,
}

fn async_carrier(ty: &IrType) -> AsyncCarrier {
    let llvm = llvm_type_complete(ty).unwrap_or_else(|_| "ptr".to_owned());
    // Scalars are boxed by their machine type, so a type the backend lowers
    // to a scalar round-trips through the matching box helper.
    let scalar = match llvm.as_str() {
        "i64" if matches!(ty, IrType::Scalar(DType::U64 | DType::USize)) => {
            Some(IrType::Scalar(DType::U64))
        }
        "i64" => Some(IrType::Scalar(DType::I64)),
        "i32" => Some(IrType::Scalar(DType::I32)),
        "i8" => Some(IrType::Scalar(DType::I8)),
        "i1" => Some(IrType::Scalar(DType::Bool)),
        "double" => Some(IrType::Scalar(DType::F64)),
        "float" => Some(IrType::Scalar(DType::F32)),
        _ => None,
    };
    if let Some(scalar) = scalar {
        return AsyncCarrier::Boxed(scalar);
    }
    // Values the GC pass refcounts are retained by the box (strings are
    // copied, native structs/trait objects are retained under RC kind 13), so
    // the slot keeps them alive after the caller releases its reference.
    // Tuples, enums and closures without runtime box helpers remain raw ptrs.
    if matches!(
        ty,
        IrType::Str | IrType::Struct { .. } | IrType::TraitObject { .. }
    ) || runtime_box_helper_for_type(ty).is_some()
        || scalar_array_parts(ty).is_some()
    {
        AsyncCarrier::Boxed(ty.clone())
    } else {
        AsyncCarrier::Raw
    }
}

/// Emit `value` as a frame/result pointer; returns it and its ownership flag.
fn async_store_value(
    out: &mut String,
    func: &IrFunction,
    value: ValueId,
    consts: &HashMap<ValueId, String>,
    emitted_types: &HashMap<ValueId, String>,
    counter: &mut u32,
) -> Result<(String, i32), CodegenError> {
    let text = llvm_val(value, consts, func);
    let ty = func
        .value_type(value)
        .cloned()
        .unwrap_or(IrType::Scalar(DType::I64));
    match async_carrier(&ty) {
        AsyncCarrier::Raw => Ok((text, 0)),
        AsyncCarrier::Boxed(carrier) => {
            let boxed = box_to_ptr(
                out,
                func,
                value,
                &text,
                Some(&carrier),
                emitted_types.get(&value).map(String::as_str),
                counter,
            )?;
            Ok((boxed, 1))
        }
    }
}

/// Define `%v{result}` of type `ty` from a frame/result pointer `raw`.
fn async_load_value(
    out: &mut String,
    raw: String,
    result: ValueId,
    ty: &IrType,
    counter: &mut u32,
) -> Result<(), CodegenError> {
    match async_carrier(ty) {
        AsyncCarrier::Raw => {
            writeln!(
                out,
                "  %v{} = getelementptr i8, ptr {}, i32 0",
                result.0, raw
            )?;
            Ok(())
        }
        AsyncCarrier::Boxed(carrier) => unbox_ptr_to_result(out, raw, result.0, &carrier, counter),
    }
}

/// The LLVM type a spilled value is emitted with.
fn async_spill_type(
    func: &IrFunction,
    value: ValueId,
    emitted_types: &HashMap<ValueId, String>,
) -> String {
    emitted_types.get(&value).cloned().unwrap_or_else(|| {
        func.value_type(value)
            .and_then(|ty| llvm_type_complete(ty).ok())
            .unwrap_or_else(|| "i64".to_owned())
    })
}

/// Give each `async_reload` the emitted LLVM type of the value spilled to the
/// same slot (the pass gives every spilled value its own slot), so a reload
/// is indistinguishable from the original value, whatever representation the
/// instruction that defined it chose.
fn async_reload_types(func: &IrFunction, emitted_types: &mut HashMap<ValueId, String>) {
    let ints: HashMap<ValueId, i64> = func
        .blocks()
        .iter()
        .flat_map(|b| &b.instrs)
        .filter_map(|instr| match instr {
            IrInstr::ConstInt { result, value, .. } => Some((*result, *value)),
            _ => None,
        })
        .collect();
    let async_calls: Vec<(&str, ValueId, i64, Option<ValueId>)> = func
        .blocks()
        .iter()
        .flat_map(|b| &b.instrs)
        .filter_map(|instr| match instr {
            IrInstr::BuiltinCall {
                result, name, args, ..
            } if name == "async_spill" || name == "async_reload" => {
                let slot = *ints.get(args.get(1)?)?;
                Some((name.as_str(), *result, slot, args.get(2).copied()))
            }
            _ => None,
        })
        .collect();
    if async_calls.is_empty() {
        return;
    }
    // A spilled value may itself be a reload (an awaited future kept in its
    // own slot), so propagate until nothing changes (chains are short).
    for _ in 0..8 {
        let mut slot_types: HashMap<i64, String> = HashMap::new();
        for &(name, _, slot, value) in &async_calls {
            if let ("async_spill", Some(value)) = (name, value) {
                slot_types.insert(slot, async_spill_type(func, value, emitted_types));
            }
        }
        let mut changed = false;
        for &(name, result, slot, _) in &async_calls {
            if name != "async_reload" {
                continue;
            }
            if let Some(ty) = slot_types.get(&slot) {
                if emitted_types.get(&result) != Some(ty) {
                    emitted_types.insert(result, ty.clone());
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

/// The literal of the `ConstStr` that defines `value`, if any.
fn const_str_literal(func: &IrFunction, value: ValueId) -> Option<String> {
    func.blocks()
        .iter()
        .flat_map(|b| &b.instrs)
        .find_map(|instr| match instr {
            IrInstr::ConstStr {
                result,
                value: text,
            } if *result == value => Some(text.clone()),
            _ => None,
        })
}

/// The task runtime calls behind `async def` / `await`; see
/// `pass::async_lower` and the executor in `iris_runtime.c`.
#[allow(clippy::too_many_arguments)]
fn emit_async_builtin(
    result: ValueId,
    name: &str,
    args: &[ValueId],
    result_ty: &IrType,
    consts: &HashMap<ValueId, String>,
    func: &IrFunction,
    emitted_types: &HashMap<ValueId, String>,
    counter: &mut u32,
    out: &mut String,
) -> Result<(), CodegenError> {
    let val = |v: ValueId| llvm_val(v, consts, func);
    let arg = |i: usize| -> Result<ValueId, CodegenError> {
        args.get(i)
            .copied()
            .ok_or_else(|| CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!("{name} is missing argument {i}"),
            })
    };
    let r = result.0;
    // Calls without a meaningful result still define %vN, so any (unlikely)
    // later use of it stays well-formed.
    let unit = |out: &mut String| writeln!(out, "  %v{r} = add i64 0, 0");
    match name {
        "async_task_new" => {
            let poll_fn = const_str_literal(func, arg(0)?).ok_or_else(|| {
                CodegenError::Unsupported {
                    backend: "llvm".into(),
                    detail: "async_task_new needs a constant poll function name".into(),
                }
            })?;
            writeln!(out, "  %v{r} = call ptr @iris_async_task_new(ptr @{poll_fn})")?;
        }
        "async_frame_set" => {
            let (stored, owned) =
                async_store_value(out, func, arg(2)?, consts, emitted_types, counter)?;
            writeln!(
                out,
                "  call void @iris_async_frame_set(ptr {}, i64 {}, ptr {stored}, i32 {owned})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            unit(out)?;
        }
        "async_frame_get" => {
            *counter += 1;
            let raw = format!("%frame_raw{}", counter);
            writeln!(
                out,
                "  {raw} = call ptr @iris_async_frame_get(ptr {}, i64 {})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            async_load_value(out, raw, result, result_ty, counter)?;
        }
        // A raw spill slot holds the value's bits, exactly as a register
        // would; see `async_reload_types` for why the types always agree.
        "async_spill" => {
            let value = arg(2)?;
            *counter += 1;
            let n = *counter;
            if let Some((elem, len)) = func.value_type(value).and_then(scalar_array_parts) {
                // The array itself: its place on the stack is gone when the
                // task goes on. A reload is that slot, so copying one back
                // copies it onto itself.
                writeln!(
                    out,
                    "  %spill{n} = call ptr @iris_async_spill_slot(ptr {}, i64 {}, i64 {})",
                    val(arg(0)?),
                    val(arg(1)?),
                    scalar_array_bytes(elem, len)?
                )?;
                emit_array_copy(out, &format!("%spill{n}"), &val(value), elem, len)?;
                return unit(out).map_err(Into::into);
            }
            let ty = async_spill_type(func, value, emitted_types);
            writeln!(out, "  %spill_end{n} = getelementptr {ty}, ptr null, i32 1")?;
            writeln!(out, "  %spill_size{n} = ptrtoint ptr %spill_end{n} to i64")?;
            writeln!(
                out,
                "  %spill{n} = call ptr @iris_async_spill_slot(ptr {}, i64 {}, i64 %spill_size{n})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            writeln!(out, "  store {ty} {}, ptr %spill{n}", val(value))?;
            unit(out)?;
        }
        "async_reload" if scalar_array_parts(result_ty).is_some() => {
            writeln!(
                out,
                "  %v{r} = call ptr @iris_async_reload_slot(ptr {}, i64 {})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
        }
        "async_reload" => {
            let ty = emitted_types.get(&result).cloned().unwrap_or_else(|| {
                llvm_type_complete(result_ty).unwrap_or_else(|_| "ptr".to_owned())
            });
            *counter += 1;
            let n = *counter;
            writeln!(
                out,
                "  %reload{n} = call ptr @iris_async_reload_slot(ptr {}, i64 {})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            writeln!(out, "  %v{r} = load {ty}, ptr %reload{n}")?;
        }
        "async_state" => {
            writeln!(out, "  %v{r} = call i64 @iris_async_state(ptr {})", val(arg(0)?))?;
        }
        "async_set_state" => {
            writeln!(
                out,
                "  call void @iris_async_set_state(ptr {}, i64 {})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            unit(out)?;
        }
        "async_schedule" => {
            writeln!(out, "  call void @iris_async_schedule(ptr {})", val(arg(0)?))?;
            unit(out)?;
        }
        "async_is_done" => {
            *counter += 1;
            let raw = format!("%done_raw{}", counter);
            writeln!(out, "  {raw} = call i32 @iris_async_is_done(ptr {})", val(arg(0)?))?;
            writeln!(out, "  %v{r} = icmp ne i32 {raw}, 0")?;
        }
        "async_wait" => {
            writeln!(
                out,
                "  call void @iris_async_wait(ptr {}, ptr {})",
                val(arg(0)?),
                val(arg(1)?)
            )?;
            unit(out)?;
        }
        "async_complete" => {
            let value = arg(1)?;
            let (stored, mut owned) =
                async_store_value(out, func, value, consts, emitted_types, counter)?;
            // Async lowering replaced a Return after GC annotation. Consume
            // its transferred +1 once the result box owns its own reference
            // (or, for a string, a copy). An already boxed result transfers
            // directly to the task instead.
            if let Some(kind) = func.value_type(value).and_then(runtime_rc_kind_for_type) {
                if owned != 0 && kind != 0 {
                    writeln!(out, "  call void @iris_release_kind(ptr {}, i32 {kind})", val(value))?;
                } else if kind == 0 {
                    owned = 1;
                }
            }
            writeln!(
                out,
                "  call void @iris_async_complete(ptr {}, ptr {stored}, i32 {owned})",
                val(arg(0)?)
            )?;
            unit(out)?;
        }
        "async_result" | "async_block_on" => {
            *counter += 1;
            let raw = format!("%task_raw{}", counter);
            writeln!(out, "  {raw} = call ptr @iris_{name}(ptr {})", val(arg(0)?))?;
            async_load_value(out, raw, result, result_ty, counter)?;
        }
        "async_sleep" => {
            writeln!(out, "  %v{r} = call ptr @iris_async_sleep(i64 {})", val(arg(0)?))?;
        }
        "async_recv" => {
            writeln!(out, "  %v{r} = call ptr @iris_async_recv(ptr {})", val(arg(0)?))?;
        }
        "async_yield" => {
            writeln!(out, "  %v{r} = call ptr @iris_async_yield()")?;
        }
        "async_readable" => {
            writeln!(out, "  %v{r} = call ptr @iris_async_readable(i64 {})", val(arg(0)?))?;
        }
        "async_writable" => {
            writeln!(out, "  %v{r} = call ptr @iris_async_writable(i64 {})", val(arg(0)?))?;
        }
        "async_any" => {
            let list_form =
                args.len() == 1 && matches!(func.value_type(args[0]), Some(IrType::List(_)));
            if list_form {
                writeln!(out, "  %v{r} = call ptr @iris_async_any_list(ptr {})", val(arg(0)?))?;
            } else {
                writeln!(out, "  %v{r} = call ptr @iris_async_any_new()")?;
                for input in args {
                    writeln!(out, "  call void @iris_async_any_add(ptr %v{r}, ptr {})", val(*input))?;
                }
            }
        }
        "async_cancel" => {
            writeln!(out, "  call void @iris_async_cancel(ptr {})", val(arg(0)?))?;
            unit(out)?;
        }
        "async_release" => {
            writeln!(out, "  call void @iris_async_release(ptr {})", val(arg(0)?))?;
            unit(out)?;
        }
        "async_is_cancelled" => {
            *counter += 1;
            let raw = format!("%cancelled_raw{}", counter);
            writeln!(out, "  {raw} = call i32 @iris_async_is_cancelled(ptr {})", val(arg(0)?))?;
            writeln!(out, "  %v{r} = icmp ne i32 {raw}, 0")?;
        }
        other => {
            return Err(CodegenError::Unsupported {
                backend: "llvm".into(),
                detail: format!(
                    "internal error: async builtin '{other}' reached code generation (an await was not lowered into a state machine?)"
                ),
            })
        }
    }
    Ok(())
}

/// The LLVM name of parameter `name`. Values are `%v<id>` and the emitter's
/// temporaries have names like `%box0` and `%cast3`; a parameter named the
/// same (a captured `v3`, say) produced "multiple definition of local value".
/// `.` cannot occur in an IRIS identifier, so `%p.<name>` collides with none.
pub(crate) fn param_ref(name: &str) -> String {
    format!("%p.{name}")
}

pub(super) fn llvm_val(v: ValueId, consts: &HashMap<ValueId, String>, func: &IrFunction) -> String {
    if let Some(c) = consts.get(&v) {
        // Emit the stored literal string unchanged.  Emit decimal literals
        // for both `float` and `double` cases — keeping the formatting
        // consistent avoids producing hex literals that may be parsed in
        // a mismatched type context later.
        return c.clone();
    }
    for param in &func.blocks()[0].params {
        if param.id == v {
            if let Some(name) = &param.name {
                return param_ref(name);
            }
        }
    }
    format!("%v{}", v.0)
}

fn block_label(name: Option<&str>, id: BlockId) -> String {
    format!("{}{}", name.unwrap_or("bb"), id.0)
}

pub(super) fn block_label_by_id(blocks: &[crate::ir::block::IrBlock], id: BlockId) -> String {
    blocks
        .iter()
        .find(|b| b.id == id)
        .map(|b| block_label(b.name.as_deref(), b.id))
        .unwrap_or_else(|| format!("bb{}", id.0))
}

/// `v` as LLVM reads it. Infinity and NaN have no decimal form: `exp(1.0e21)`
/// folds to infinity and came out as `inf.0`.
fn fmt_float(v: f64) -> String {
    if !v.is_finite() {
        return format!("0x{:016X}", v.to_bits());
    }
    let s = format!("{}", v);
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{}.0", s)
    }
}

fn llvm_escape_string(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'"' => out.push_str("\\22"),
            b'\\' => out.push_str("\\5C"),
            b'\n' => out.push_str("\\0A"),
            b'\r' => out.push_str("\\0D"),
            b'\t' => out.push_str("\\09"),
            0x20..=0x7E => out.push(b as char),
            other => out.push_str(&format!("\\{:02X}", other)),
        }
    }
    out
}

/// Whether `func` stores any runtime-error position, and so needs the file
/// table set on entry. A standard-library function stores none: a failure in
/// it is reported at the line that called it.
fn needs_loc_slot(
    module: &IrModule,
    func: &IrFunction,
    scalar_arrays: &HashSet<ValueId>,
    unboxed_map_gets: &HashSet<ValueId>,
) -> bool {
    let Some(src) = module.source.as_deref() else {
        return false;
    };
    func.blocks().iter().any(|block| {
        let spans = func.error_spans(block);
        block.instrs.iter().zip(spans).any(|(instr, span)| {
            instr_can_fail_or_call(module, func, scalar_arrays, unboxed_map_gets, instr)
                && span.is_some_and(|byte| src.locate(byte).is_some())
        })
    })
}

fn is_checked_int_binop(instr: &IrInstr) -> bool {
    matches!(
        instr,
        IrInstr::BinOp {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::FloorDiv | BinOp::Mod,
            ty: IrType::Scalar(DType::I64 | DType::I32),
            ..
        }
    )
}

/// Whether `callee` is defined in `module` and carries its own source error
/// spans (so callers do not need to write `@iris_loc_slot` before calling it).
fn callee_has_own_spans(module: &IrModule, callee: &str) -> bool {
    let Some(src) = module.source.as_deref() else {
        return false;
    };
    let Some(callee_fn) = module.function_by_name(callee) else {
        return false;
    };
    if callee_fn.blocks().iter().any(|b| {
        (0..b.instrs.len()).any(|i| {
            callee_fn
                .error_span(b.id.0, i)
                .is_some_and(|byte| src.locate(byte).is_some())
        })
    }) {
        return true;
    }
    !callee_fn.blocks().iter().any(|b| {
        b.instrs.iter().any(|instr| {
            is_checked_int_binop(instr)
                || matches!(
                    instr,
                    IrInstr::Load { .. }
                        | IrInstr::Store { .. }
                        | IrInstr::ListPop { .. }
                        | IrInstr::ParFor { .. }
                        | IrInstr::OptionUnwrap { .. }
                        | IrInstr::ResultUnwrap { .. }
                        | IrInstr::ResultUnwrapErr { .. }
                        | IrInstr::StrIndex { .. }
                        | IrInstr::Panic { .. }
                        | IrInstr::CallClosure { .. }
                        | IrInstr::CallExtern { .. }
                        | IrInstr::BuiltinCall { .. }
                        | IrInstr::Call { .. }
                        | IrInstr::ArrayLoad { .. }
                        | IrInstr::ArrayStore { .. }
                        | IrInstr::ListGet { .. }
                        | IrInstr::ListSet { .. }
                )
        })
    })
}

/// `iris_loc`'s layout, which the runtime decodes: file index, line, column.
pub(crate) fn pack_location(file: usize, line: u32, col: u32) -> i64 {
    ((file as i64) << 44) | ((line as i64 & 0xFF_FFFF) << 20) | (col as i64 & 0xF_FFFF)
}

/// Instructions whose location must be recorded in `iris_loc` before they run
/// (calls that don't track their own spans and non-inline traps; checked integer
/// ops, fixed scalar arrays, and fast `i64`/`f64` list indexing pass their
/// location to `__iris_*` helpers and only store on the cold failure branch).
fn instr_can_fail_or_call(
    module: &IrModule,
    func: &IrFunction,
    scalar_arrays: &HashSet<ValueId>,
    unboxed_map_gets: &HashSet<ValueId>,
    instr: &IrInstr,
) -> bool {
    match instr {
        IrInstr::ArrayLoad { array, .. } | IrInstr::ArrayStore { array, .. } => {
            !scalar_arrays.contains(array)
        }
        IrInstr::ListGet { elem_ty, .. } => {
            !matches!(elem_ty, IrType::Scalar(DType::I64 | DType::F64))
        }
        IrInstr::ListSet { list, value, .. } => {
            let inferred = match func.value_type(*list) {
                Some(IrType::List(inner)) => Some((**inner).clone()),
                _ => inferred_value_type(func, *value, func.value_type(*value)),
            };
            !matches!(
                inferred.as_ref(),
                Some(IrType::Scalar(DType::I64 | DType::F64))
            )
        }
        IrInstr::Call { callee, .. } => !callee_has_own_spans(module, callee),
        IrInstr::BinOp { op, ty, .. } => {
            matches!(ty, IrType::Sparse(_) | IrType::Tensor { .. })
                || (*op == BinOp::Pow && IntKind::of(ty).is_some())
        }
        IrInstr::OptionUnwrap { operand, .. } => !unboxed_map_gets.contains(operand),
        IrInstr::ListPop { .. }
        | IrInstr::AtomicAdd { .. }
        | IrInstr::Load { .. }
        | IrInstr::Store { .. }
        | IrInstr::ParFor { .. }
        | IrInstr::ResultUnwrap { .. }
        | IrInstr::ResultUnwrapErr { .. }
        | IrInstr::StrIndex { .. }
        | IrInstr::StrRepeat { .. }
        | IrInstr::Panic { .. } => true,
        _ => is_call_like(instr),
    }
}

/// The integer type `what` is done at.
fn int_kind(ty: &IrType, what: &str) -> Result<IntKind, CodegenError> {
    IntKind::of(ty).ok_or_else(|| CodegenError::Unsupported {
        backend: "llvm".into(),
        detail: format!("{what} on a value of type `{ty}`"),
    })
}

/// Instructions that run other code, which may store its own position.
fn is_call_like(instr: &IrInstr) -> bool {
    matches!(
        instr,
        IrInstr::Call { .. }
            | IrInstr::CallClosure { .. }
            | IrInstr::CallExtern { .. }
            | IrInstr::BuiltinCall { .. }
    )
}

/// The index arguments of `iris_tensor_get_at` / `iris_tensor_set_at`: how
/// many, then each widened to `i64`.
fn tensor_index_args(
    out: &mut String,
    func: &IrFunction,
    val: &dyn Fn(ValueId) -> String,
    indices: &[ValueId],
    counter: &mut u32,
) -> Result<String, CodegenError> {
    let mut args = vec![format!("i32 {}", indices.len())];
    for idx in indices {
        let v = match func.value_type(*idx) {
            Some(IrType::Scalar(d))
                if *d != DType::I64 && (d.is_integer() || *d == DType::Bool) =>
            {
                let wide = format!("%tidx{}", counter);
                *counter += 1;
                let from = llvm_type_complete(&IrType::Scalar(*d))?;
                let ext = if matches!(d, DType::I8 | DType::I32) {
                    "sext"
                } else {
                    "zext"
                };
                writeln!(out, "  {wide} = {ext} {from} {} to i64", val(*idx))?;
                wide
            }
            _ => val(*idx),
        };
        args.push(format!("i64 {v}"));
    }
    Ok(args.join(", "))
}
