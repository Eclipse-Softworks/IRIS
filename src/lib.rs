//! IRIS: Intermediate Representation for Intelligent Systems.
//!
#![allow(clippy::collapsible_match)]
#![allow(clippy::useless_conversion)]

//! Compiler pipeline:
//!
//! ```text
//! source (.iris) → Lexer → [Tokens] → Parser → [AST]
//!   → Lowerer → [IrModule] → PassManager → Codegen → output
//! ```
//!
//! Types come from the source type checker (`lower::typeck`) before
//! lowering; the IR has no "not yet known" type.
//!
//! Passes (in order):
//!  1. `ValidatePass`      — SSA structural correctness
//!  2. `TypeInferPass`     — type consistency
//!  3. `ConstFoldPass`     — constant arithmetic + identity simplification
//!  4. `StrengthReducePass`— strength reduction (pow→mul, div-by-const, etc.)
//!  5. `CopyPropPass`      — copy propagation
//!  6. `OpExpandPass`      — expand elementwise calls to TensorOp::Unary
//!  7. `LicmPass`          — loop-invariant code motion
//!  8. `InlinePass`        — inline small single-block callees
//!  9. `LoopUnrollPass`    — unroll constant-bound loops (≤8 iterations)
//! 10. `ExhaustivePass`    — exhaustive match checking for enums
//! 11. `DcePass`           — dead code elimination
//! 12. `CsePass`           — common subexpression elimination
//! 13. `ShapeCheckPass`    — tensor shape consistency
//! 14. `GcAnnotatePass`    — insert Retain/Release for heap-allocated values

pub mod attached;
pub mod bench;
pub mod cache;
pub mod cli;
pub mod codegen;
pub mod compiler;
pub mod completions;
pub mod dap;
mod dap_native;
mod dap_run;
pub mod debugger;
pub mod devtools;
pub mod diagnostics;
pub mod docs;
pub mod error;
pub mod evolution;
pub mod explain;
pub mod formatter;
pub mod hir;
pub mod interp;
pub mod ir;
pub mod lower;
pub mod lsp;
mod lsp_docs;
pub mod meta;
pub mod package_manager;
pub mod parser;
pub mod pass;
pub mod pkg;
pub mod preprocessor;
pub mod profiler;
pub mod proto;
pub mod query;
pub mod repl;
pub mod run_cache;
pub mod runtime_bindings;
pub mod sandbox;
pub mod security;
pub mod setup;
pub mod stdlib;
pub mod test_runner;
pub mod thir;
pub mod tx_journal;
pub mod upgrade;

pub mod agent;
pub mod bindgen;
pub mod inference;
pub mod rl;

pub use codegen::ir_serial::{deserialize_module, serialize_module};
pub use compiler::FileCompiler;

static PROGRAM_ARGS: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

/// Set what `args()` returns to a program: `program` (its path) first, then
/// `args`. A native binary gets the same shape from its own argv; the
/// interpreter and the native run behind `--emit eval` take it from here.
pub fn set_program_args(program: &str, args: &[String]) {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(program.to_owned());
    argv.extend(args.iter().cloned());
    *PROGRAM_ARGS.lock().unwrap_or_else(|p| p.into_inner()) = Some(argv);
}

/// The argument vector set by [`set_program_args`], if any.
pub fn program_args() -> Option<Vec<String>> {
    PROGRAM_ARGS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}
pub use debugger::{DebugSession, TraceEntry};
pub use error::Error;
pub use ir::module::IrModule;
pub use lsp::{LspDiagnostic, LspState};
pub use parser::ast::{AstBring, BringPath};
pub use pass::{
    CopyPropPass, ExhaustivePass, GcAnnotatePass, InlinePass, IrWarning, LicmPass, LoopUnrollPass,
    StrengthReducePass,
};
pub use repl::ReplState;

/// Compiles an IRIS source string with error recovery, returning a partial AST
/// and all accumulated parse errors. Useful for IDE/LSP workflows where you
/// want diagnostics for *every* error, not just the first.
pub fn compile_with_recovery(
    source: &str,
) -> (crate::parser::ast::AstModule, Vec<crate::error::ParseError>) {
    use crate::parser::lexer::Lexer;
    use crate::parser::parse::Parser;

    match Lexer::new(source).tokenize() {
        Ok(tokens) => {
            let mut parser = Parser::new(&tokens);
            parser.parse_module_recovering()
        }
        Err(e) => {
            // Lexer error — return empty module + the lex error.
            (
                crate::parser::ast::AstModule {
                    source_lines: None,
                    is_trial: false,
                    carries_state: false,
                    private_items: std::collections::HashSet::new(),
                    name_uses: crate::compiler::which_file::NameUses::default(),
                    module_brings: std::collections::HashMap::new(),
                    enums: vec![],
                    structs: vec![],
                    functions: vec![],
                    models: vec![],
                    consts: vec![],
                    type_aliases: vec![],
                    traits: vec![],
                    impls: vec![],
                    effects: vec![],
                    brings: vec![],
                    extern_fns: vec![],
                    modules: vec![],
                    macros: vec![],
                    state_vars: vec![],
                },
                vec![e],
            )
        }
    }
}

/// Controls what the `compile()` function emits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmitKind {
    /// Pretty-printed IRIS IR text.
    Ir,
    /// Scalar LLVM IR with full arithmetic, comparison, and control-flow bodies.
    Llvm,
    /// Complete LLVM IR: named struct types, typed calls, alloca for fixed arrays.
    LlvmComplete,
    /// CUDA/NVPTX LLVM IR: kernel functions, thread/block IDs, !nvvm.annotations.
    Cuda,
    /// Compiled PTX text generated from the CUDA/NVPTX backend via clang.
    CudaPtx,
    /// SIMD-annotated LLVM IR: `<N x T>` vector types, AVX2 target, !llvm.loop metadata.
    Simd,
    /// JIT compilation: compile via LLVM/clang and run natively.
    Jit,
    /// PGO instrumented IR: block counters, @__llvm_profile_instrument_target.
    PgoInstrument,
    /// PGO optimized IR: branch weights from profile, hot/cold annotations.
    PgoOptimize,
    /// High-level computation graph text (for model definitions).
    Graph,
    /// The ONNX model in protobuf text format: the same model as `OnnxBinary`.
    Onnx,
    /// Execute the first function with no arguments and return the result as text.
    Eval,
    /// Binary ONNX protobuf (valid ModelProto bytes, base64-encoded for string return).
    OnnxBinary,
    /// Native binary: emit LLVM IR text intended for clang compilation via `build_binary()`.
    /// `compile()` returns the LLVM IR text; use `codegen::build_binary()` to produce an exe.
    Binary,
    /// TensorRT backend compiler target.
    TensorRt,
    /// CPython C-extension module source code with PyMethodDef, argument unboxing, and PyInit entry point.
    PythonExt,
}

/// Compiles multiple IRIS source strings together, supporting `bring module_name`,
/// `bring "file.iris"`, and `bring std.name` to import public definitions.
///
/// `sources` is a slice of `(module_name, source_code)` pairs.
/// `main_module` is the name of the entry-point module.
pub fn compile_multi(
    sources: &[(&str, &str)],
    main_module: &str,
    emit: EmitKind,
) -> Result<String, Error> {
    let mut main_ast = compile_multi_to_ast(sources, main_module)?;
    compile_ast(&mut main_ast, main_module, emit, 1_000_000, 0, None)
}

/// Internal: parse+merge all brought modules into a single merged `AstModule`.
pub fn compile_multi_to_ast(
    sources: &[(&str, &str)],
    main_module: &str,
) -> Result<crate::parser::ast::AstModule, Error> {
    let mut compiler = compiler::FileCompiler::new();
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::path::PathBuf;

    // Parse all provided modules with error recovery.
    let mut parsed: HashMap<&str, crate::parser::ast::AstModule> = HashMap::new();
    for (name, src) in sources {
        // Reserve the internal stdlib namespace even for caller-supplied names.
        let path = PathBuf::from(format!("<source>/{name}.iris"));
        let ast = compiler.parse_source_from(src, &path)?;
        parsed.insert(name, ast);
    }

    // Remove the main module.
    let mut main_ast = parsed.remove(main_module).ok_or_else(|| {
        Error::Parse(crate::error::ParseError::UnexpectedToken {
            expected: format!("module named '{}'", main_module),
            found: "not found".to_owned(),
            span: crate::parser::lexer::Span::at(0),
        })
    })?;

    // BFS over brings; handles transitivity.
    let mut brought = crate::compiler::Brought::default();
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();

    // Seed from main's brings.
    for bring in &main_ast.brings {
        let key = bring_key(&bring.path);
        if visited.insert(key.clone()) {
            queue.push_back(key);
        }
    }

    while let Some(key) = queue.pop_front() {
        // Try to resolve: first by File stem (look up in `parsed`), then by Stdlib.
        let dep_ast_opt: Option<crate::parser::ast::AstModule> =
            if let Some(lib_name) = key.strip_prefix("std:") {
                crate::stdlib::stdlib_source(lib_name)
                    .map(|src| {
                        let path = PathBuf::from(format!("<stdlib>/{lib_name}.iris"));
                        compiler.parse_source_from(src, &path)
                    })
                    .transpose()?
            } else {
                // Key is the stem name (e.g., "utils" from "utils.iris" or legacy "utils").
                parsed.remove(key.as_str())
            };

        if let Some(dep) = dep_ast_opt {
            let mod_name = if let Some(lib_name) = key.strip_prefix("std:") {
                lib_name.replace(['.', '-'], "_")
            } else {
                key.replace(['.', '-'], "_")
            };
            // Enqueue dep's own brings.
            for bring in &dep.brings {
                let dep_key = bring_key(&bring.path);
                if visited.insert(dep_key.clone()) {
                    queue.push_back(dep_key);
                }
            }
            brought.add(dep, &mod_name);
        }
    }

    brought.merge_into(&mut main_ast);
    main_ast.source_lines = compiler
        .take_source_map()
        .map(|map| std::sync::Arc::new(map.lines()));
    Ok(main_ast)
}

/// Compute a lookup key from a `BringPath`.
fn bring_key(path: &crate::parser::ast::BringPath) -> String {
    use crate::parser::ast::BringPath;
    match path {
        BringPath::File(p) => {
            // Strip .iris extension to get the stem (module name).
            p.trim_end_matches(".iris").to_owned()
        }
        BringPath::Stdlib(name) => format!("std:{}", name),
    }
}

/// Process-wide flag for strict effect checking.
///
/// Set by `--strict-effects` on the CLI (via [`set_strict_effects`]) or by the
/// `IRIS_STRICT_EFFECTS` environment variable. A static is used rather than a
/// parameter because `compile_ast` has many call sites across the CLI, REPL,
/// LSP and test harness, and the flag is a whole-process compilation mode.
static STRICT_EFFECTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Enable strict effect checking for this process. Called by the CLI when
/// `--strict-effects` is passed.
pub fn set_strict_effects(on: bool) {
    STRICT_EFFECTS.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// True when strict effect checking is on, from either the flag or the env var.
pub fn strict_effects_enabled() -> bool {
    if STRICT_EFFECTS.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    std::env::var("IRIS_STRICT_EFFECTS")
        .map(|v| v == "1" || v.to_lowercase() == "true")
        .unwrap_or(false)
}

/// Affine ownership is enforced for all user programs, including library clients.
pub const fn strict_ownership_enabled() -> bool {
    true
}

/// Retained for source compatibility. Ownership checks cannot be disabled.
#[deprecated(note = "ownership checks are always enabled")]
pub fn set_strict_ownership(_on: bool) {}

/// Runs the effect checker. In strict mode a violation is an error of the
/// program, with its place in the source; otherwise it is one of the
/// `warnings`, since the program is then built all the same.
fn check_effects(
    ast: &crate::parser::ast::AstModule,
    strict: bool,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    use crate::error::LowerError;
    let mut checker = crate::pass::effect_checker::EffectChecker::new(strict);
    checker.run(ast);
    for warning in &checker.warnings {
        warnings.push(format!("warning: {}", warning.message));
    }
    if !strict {
        for (code, finding) in &checker.errors {
            warnings.push(format!("warning[{code}]: {}", finding.message));
        }
        return Ok(());
    }
    let mut errors: Vec<LowerError> = checker
        .errors
        .into_iter()
        .map(|(code, diag)| LowerError::rich(code, diag))
        .collect();
    match errors.len() {
        0 => Ok(()),
        1 => Err(Error::Lower(errors.pop().expect("one error"))),
        _ => Err(Error::Lower(LowerError::Multiple(errors))),
    }
}

/// Internal: compile a pre-built `AstModule` through the full pipeline to an `IrModule`.
/// Used when building native binaries so we can pass the module to `build_binary`.
pub fn compile_ast_to_module(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    dump_ir_after: Option<&str>,
) -> Result<IrModule, Error> {
    compile_ast_to_module_with_effect_mode(
        ast_module,
        module_name,
        dump_ir_after,
        strict_effects_enabled(),
    )
}

/// A REPL input, compiled.
pub(crate) struct CompiledInput {
    pub module: IrModule,
    /// What `entry` returns, and that type as a program would write it.
    pub returns: crate::ir::types::IrType,
    pub generic_types: std::collections::HashSet<String>,
}

/// Compiles the program around a REPL input, whose function is `entry`. Its
/// closures are numbered from `first_closure`.
pub(crate) fn compile_input(
    ast: &mut crate::parser::ast::AstModule,
    entry: &str,
    first_closure: u32,
) -> Result<CompiledInput, Error> {
    let generic_types = ast
        .structs
        .iter()
        .filter(|record| !record.type_params.is_empty())
        .map(|record| record.name.name.clone())
        .collect();
    let module = with_compiler_stack(ast.source_lines.clone(), || {
        crate::lower::number_closures_from(first_closure);
        compile_ast_to_module_with_effect_mode_inner(
            ast,
            "repl",
            None,
            strict_effects_enabled(),
            PassPipeline::Standard,
        )
    })?;
    let returns = module
        .function_by_name(entry)
        .map(|func| func.return_ty.clone())
        .unwrap_or(crate::ir::types::IrType::Infer);
    Ok(CompiledInput {
        module,
        returns,
        generic_types,
    })
}

/// Compile a pre-built AST with an explicit effect policy.
///
/// Unlike [`set_strict_effects`], this does not mutate process-global state.
/// Promotion authorities and language servers can therefore compile untrusted
/// candidates concurrently without one request weakening another request's
/// effect checks.
pub fn compile_ast_to_module_with_effect_mode(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    dump_ir_after: Option<&str>,
    strict_effects: bool,
) -> Result<IrModule, Error> {
    with_compiler_stack(ast_module.source_lines.clone(), || {
        compile_ast_to_module_with_effect_mode_inner(
            ast_module,
            module_name,
            dump_ir_after,
            strict_effects,
            PassPipeline::Standard,
        )
    })
}

fn compile_ast_to_module_with_effect_mode_inner(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    dump_ir_after: Option<&str>,
    strict_effects: bool,
    pipeline: PassPipeline,
) -> Result<IrModule, Error> {
    let mut warnings = Vec::new();
    let result = run_stages(
        ast_module,
        module_name,
        dump_ir_after,
        strict_effects,
        pipeline,
        &mut warnings,
    );
    if result.is_ok() || !ast_module.is_trial {
        warnings.into_iter().for_each(run_cache::warn);
    }
    result
}

/// The checks, lowering and passes.
fn run_stages(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    dump_ir_after: Option<&str>,
    strict_effects: bool,
    pipeline: PassPipeline,
    warnings: &mut Vec<String>,
) -> Result<IrModule, Error> {
    use crate::lower::{lower, lower_graph_to_ir, lower_model};
    use crate::pass::infer_shapes;
    use crate::pass::variance_checker::VarianceChecker;

    let started = std::time::Instant::now();
    // Flatten inline modules before passes.
    crate::compiler::flatten_inline_modules(ast_module);
    crate::compiler::aliases::expand(ast_module)?;

    // Inject default method bodies from trait definitions into impls.
    crate::compiler::inject_default_impl_methods(ast_module);

    // Desugar yield into list accumulator pattern before passes.
    crate::compiler::desugar_yield(ast_module);

    // Expand macro calls before any passes or lowering.
    crate::compiler::expand_macros(ast_module);
    crate::compiler::aliases::expand(ast_module)?;

    VarianceChecker::new()
        .run(ast_module)
        .map_err(Error::Pass)?;

    // Borrow checking, bindings and type names, before lowering.
    run_ast_checks(ast_module, warnings)?;

    // Effect checker (non-strict by default; emits warnings only).
    // `--strict-effects` / IRIS_STRICT_EFFECTS=1 requires explicit `effect`
    // clauses on effectful functions AND that each clause covers what the body
    // actually does — and makes a violation fail the build.
    check_effects(ast_module, strict_effects, warnings)?;
    if ast_module.carries_state {
        crate::compiler::state_codec::add(ast_module);
    }
    codegen::build::report_step("checked the program", started);

    let started = std::time::Instant::now();
    crate::compiler::kept_parts::expand(ast_module)?;
    let mut ir_module = lower(ast_module, module_name)?;
    let found = crate::lower::typeck::take_warnings();
    warnings.extend(found.iter().filter_map(render_warning));
    codegen::build::report_step("typed and lowered it", started);
    let started = std::time::Instant::now();
    ir_module.source = take_pending_source();
    for model in &ast_module.models {
        let graph = lower_model(model)?;
        let shapes = infer_shapes(&graph)?;
        let func = lower_graph_to_ir(&graph, &shapes)?;
        ir_module
            .add_function(func)
            .map_err(|_| crate::error::LowerError::DuplicateFunction {
                name: model.name.name.clone(),
                span: model.name.span,
            })?;
    }
    if pipeline == PassPipeline::Debug {
        run_debug_passes(&mut ir_module)?;
        return Ok(ir_module);
    }
    if pipeline == PassPipeline::Check {
        run_checking_passes(&mut ir_module)?;
        return Ok(ir_module);
    }
    let mut pm = crate::pass::build_standard_pipeline();
    if let Some(pass_name) = dump_ir_after {
        pm.set_dump_after(pass_name);
    }
    // Native runtime errors name their line from these positions; keep them
    // across the passes, as the debug pipeline does.
    crate::lower::typeck::compare_after_lowering(&ir_module);
    let lines = ir_module
        .source
        .is_some()
        .then(|| crate::ir::function::LineSnapshot::capture(ir_module.functions()));
    pm.run(&mut ir_module).map_err(|(_, e)| Error::Pass(e))?;
    if let Some(lines) = lines {
        lines.restore(&mut ir_module.functions);
    }
    crate::lower::typeck::after_passes(&ir_module);
    codegen::build::report_step("ran the passes", started);
    Ok(ir_module)
}

/// Internal: compile a pre-built `AstModule` through the full pipeline.
/// Size of the stack the compiler pipeline runs on.
///
/// 64 MiB. Lowering, monomorphisation and the AST passes all recurse over
/// program structure, and on real inputs that goes deeper than a small stack
/// allows. The effect was that the *same program* compiled from the CLI, whose
/// main thread gets 8 MiB, and crashed with STATUS_STACK_OVERFLOW inside a Rust
/// test thread, whose default is far smaller — so a defect appeared or vanished
/// depending on who called the compiler. Anyone embedding `iris::compile` from a
/// worker thread hit the same cliff.
///
/// Four times as much in a build without optimisation, where a call of the
/// interpreter takes about 190 KB: the 500 calls that `InterpOptions` allows
/// did not fit, and endless recursion ended the process instead of the program.
/// Only the part that is used takes memory.
const COMPILER_STACK_BYTES: usize = if cfg!(debug_assertions) { 256 } else { 64 } * 1024 * 1024;

/// Default interpreter call-depth limit.
///
/// Empirical: a tail-recursive `sum_to` survives 300 frames and overflows
/// between 300 and 400 on a 64 MiB stack. Set below that so the guard produces
/// a diagnostic rather than letting the process die.
pub(crate) const INTERP_DEFAULT_MAX_DEPTH: usize = 250;

/// Runs the compiler pipeline on a thread with a guaranteed stack.
///
/// rustc does the same thing for the same reason. This makes available stack
/// depth a property of the compiler rather than of the caller; reducing the
/// recursion itself is still worthwhile, but no longer load-bearing for
/// correctness.
///
/// A scoped thread is used so the closure can borrow its arguments, and a panic
/// is re-raised on the calling thread so behaviour is unchanged.
fn with_compiler_stack<T: Send>(
    pending: Option<std::sync::Arc<crate::ir::module::SourceLines>>,
    f: impl FnOnce() -> T + Send,
) -> T {
    // The pending source is thread-local: carry it to the compiler thread.
    let f = move || {
        PENDING_SOURCE.with(|p| *p.borrow_mut() = pending);
        f()
    };
    std::thread::scope(|scope| {
        // `spawn_scoped` consumes the closure, so a failed spawn leaves no way to
        // run it inline. Spawning a thread only fails when the OS is out of
        // resources, which nothing here could recover from anyway.
        let handle = std::thread::Builder::new()
            .stack_size(COMPILER_STACK_BYTES)
            .name("iris-compile".to_owned())
            .spawn_scoped(scope, f)
            .expect("iris: could not spawn the compiler thread");
        match handle.join() {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

fn compile_ast(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    emit: EmitKind,
    max_steps: usize,
    max_depth: usize,
    dump_ir_after: Option<&str>,
) -> Result<String, Error> {
    with_compiler_stack(ast_module.source_lines.clone(), || {
        compile_ast_inner(
            ast_module,
            module_name,
            emit,
            max_steps,
            max_depth,
            dump_ir_after,
        )
    })
}

fn compile_ast_inner(
    ast_module: &mut crate::parser::ast::AstModule,
    module_name: &str,
    emit: EmitKind,
    max_steps: usize,
    max_depth: usize,
    dump_ir_after: Option<&str>,
) -> Result<String, Error> {
    use crate::codegen::cuda::emit_cuda;
    use crate::codegen::graph_printer::emit_graph_text;
    use crate::codegen::jit::emit_jit;
    use crate::codegen::llvm_ir::emit_llvm_ir;
    use crate::codegen::onnx::emit_onnx_text;
    use crate::codegen::onnx_binary::emit_onnx_binary;
    use crate::codegen::pgo::{emit_pgo_instrument, emit_pgo_optimize};
    use crate::codegen::printer::emit_ir_text;
    use crate::codegen::python_ext::emit_python_ext;
    use crate::codegen::simd::emit_simd;
    use crate::lower::{lower, lower_graph_to_ir, lower_model};
    use crate::pass::infer_shapes;
    use crate::pass::{DeadNodePass, GraphPassManager};

    // Flatten inline modules before any processing.
    crate::compiler::flatten_inline_modules(ast_module);
    crate::compiler::aliases::expand(ast_module)?;

    // Inject default method bodies from trait definitions into impls.
    crate::compiler::inject_default_impl_methods(ast_module);

    // Desugar yield into list accumulator pattern before passes.
    crate::compiler::desugar_yield(ast_module);

    // Expand macro calls before any passes or lowering.
    crate::compiler::expand_macros(ast_module);
    crate::compiler::aliases::expand(ast_module)?;

    if emit == EmitKind::Graph {
        let mut out = String::new();
        for model in &ast_module.models {
            let graph = lower_model(model)?;
            out.push_str(&emit_graph_text(&graph)?);
        }
        return Ok(out);
    }

    if emit == EmitKind::Onnx || emit == EmitKind::OnnxBinary || emit == EmitKind::TensorRt {
        // A binary model file holds one model.
        if emit != EmitKind::Onnx && ast_module.models.len() != 1 {
            return Err(Error::Codegen(crate::error::CodegenError::Unsupported {
                backend: if emit == EmitKind::TensorRt { "tensorrt" } else { "onnx" }.into(),
                detail: format!(
                    "an ONNX model or TensorRT engine is built from one `model`; this program defines {}",
                    ast_module.models.len()
                ),
            }));
        }
        let mut out = String::new();
        for model in &ast_module.models {
            let mut graph = lower_model(model)?;
            let mut gpm = GraphPassManager::new();
            gpm.add_pass(DeadNodePass);
            gpm.run(&mut graph).map_err(|(_, e)| Error::Pass(e))?;
            let shapes = infer_shapes(&graph)?;
            if emit == EmitKind::Onnx {
                out.push_str(&emit_onnx_text(&graph, &shapes)?);
            } else {
                // Bytes, as hex: `-o` writes the bytes themselves.
                let mut bytes = emit_onnx_binary(&graph, &shapes)?;
                if emit == EmitKind::TensorRt {
                    bytes = crate::codegen::tensorrt::build_engine(&graph, &bytes)?;
                }
                let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
                out.push_str(&hex);
            }
        }
        return Ok(out);
    }

    let mut ir_module = {
        use crate::pass::variance_checker::VarianceChecker;
        VarianceChecker::new()
            .run(ast_module)
            .map_err(Error::Pass)?;

        // Borrow checking, bindings and type names, before lowering.
        let mut warnings = Vec::new();
        run_ast_checks(ast_module, &mut warnings)?;

        // Effect checker — see the note at the other call site.
        let checked = check_effects(ast_module, strict_effects_enabled(), &mut warnings);
        warnings.into_iter().for_each(run_cache::warn);
        checked?;
        crate::compiler::kept_parts::expand(ast_module)?;
        let mut lowered = lower(ast_module, module_name)?;
        let found = crate::lower::typeck::take_warnings();
        found
            .iter()
            .filter_map(render_warning)
            .for_each(run_cache::warn);
        lowered.source = take_pending_source();
        lowered
    };

    for model in &ast_module.models {
        let graph = lower_model(model)?;
        let shapes = infer_shapes(&graph)?;
        let func = lower_graph_to_ir(&graph, &shapes)?;
        ir_module
            .add_function(func)
            .map_err(|_| crate::error::LowerError::DuplicateFunction {
                name: model.name.name.clone(),
                span: model.name.span,
            })?;
    }

    let mut pm = crate::pass::build_standard_pipeline();
    if let Some(pass_name) = dump_ir_after {
        pm.set_dump_after(pass_name);
    }
    // Native runtime errors name their line from these positions; keep them
    // across the passes, as the debug pipeline does.
    crate::lower::typeck::compare_after_lowering(&ir_module);
    let lines = ir_module
        .source
        .is_some()
        .then(|| crate::ir::function::LineSnapshot::capture(ir_module.functions()));
    pm.run(&mut ir_module).map_err(|(_, e)| Error::Pass(e))?;
    if let Some(lines) = lines {
        lines.restore(&mut ir_module.functions);
    }
    crate::lower::typeck::after_passes(&ir_module);

    match emit {
        EmitKind::Ir => Ok(emit_ir_text(&ir_module)?),
        EmitKind::Llvm | EmitKind::LlvmComplete | EmitKind::Binary => Ok(emit_llvm_ir(&ir_module)?),
        EmitKind::Cuda => Ok(emit_cuda(&ir_module)?),
        EmitKind::CudaPtx => Ok(crate::codegen::cuda::emit_cuda_ptx(&ir_module)?),
        EmitKind::Simd => Ok(emit_simd(&ir_module)?),
        EmitKind::Jit => Ok(emit_jit(&ir_module)?),
        EmitKind::PgoInstrument => Ok(emit_pgo_instrument(&ir_module)?),
        EmitKind::PgoOptimize => {
            let profile = crate::codegen::pgo::profile().ok_or_else(|| {
                crate::error::CodegenError::Unsupported {
                    backend: "pgo".into(),
                    detail:
                        "`--emit pgo-optimize` applies a profile: give it with `--pgo-use FILE` \
                         (record one by running a `--pgo-generate` build)"
                            .into(),
                }
            })?;
            Ok(emit_pgo_optimize(&ir_module, &profile)?)
        }
        EmitKind::Graph | EmitKind::Onnx | EmitKind::OnnxBinary => unreachable!(),
        EmitKind::Eval => eval_ir_module_internal(&ir_module, max_steps, max_depth),
        EmitKind::TensorRt => unreachable!("built from the model above"),
        EmitKind::PythonExt => Ok(emit_python_ext(&ir_module)?),
    }
}

/// Compiles an IRIS source string to a fully-optimized `IrModule`.
///
/// Runs all standard passes (validate, type-infer, const-fold, strength-reduce,
/// op-expand, DCE, CSE, shape-check).  Useful before calling `serialize_module`.
pub fn compile_to_module(source: &str, module_name: &str) -> Result<IrModule, Error> {
    let mut ast_module = parse_recovering(source)?;
    compile_ast_to_module(&mut ast_module, module_name, None)
}

/// Compile source through the complete pipeline while enforcing explicit
/// effect declarations, without changing the process-wide CLI setting.
pub fn compile_to_module_strict(source: &str, module_name: &str) -> Result<IrModule, Error> {
    let mut ast_module =
        compiler::FileCompiler::new().compile_source_stdlib_only_to_ast(source, module_name)?;
    ast_module.carries_state = true;
    compile_ast_to_module_with_effect_mode(&mut ast_module, module_name, None, true)
}

/// Source text that the operator trusts: it may use the standard library, and
/// needs no effect clauses.
pub(crate) fn compile_trusted_source(source: &str, module_name: &str) -> Result<IrModule, Error> {
    let mut ast_module =
        compiler::FileCompiler::new().compile_source_stdlib_only_to_ast(source, module_name)?;
    compile_ast_to_module(&mut ast_module, module_name, None)
}

/// Compiles an IRIS source string to a `IrModule` suitable for debugging.
///
/// Runs standard passes but skips heavy optimizations (inlining, DCE, loop unrolling)
/// to preserve call frames, loop structures, and all local variables for the debugger.
pub fn compile_to_module_debug(source: &str, module_name: &str) -> Result<IrModule, Error> {
    let mut ast_module = parse_recovering(source)?;
    crate::compiler::aliases::expand(&mut ast_module)?;
    crate::compiler::kept_parts::expand(&mut ast_module)?;
    let mut ir = crate::lower::lower(&ast_module, module_name)?;
    ir.source = take_pending_source();
    run_debug_passes(&mut ir)?;
    Ok(ir)
}

/// Compile a file for a native debug build: the full front end (brings,
/// macros, borrow and effect checks) with the debug pass pipeline. The
/// returned [`compiler::SourceMap`] resolves every span in the module --
/// including those from brought modules -- to a file and position.
pub fn compile_file_to_module_debug(
    path: &std::path::Path,
) -> Result<(IrModule, compiler::SourceMap), Error> {
    let mut file_compiler = compiler::FileCompiler::new();
    file_compiler.disable_cache();
    file_compiler.enable_source_map();
    let mut ast = file_compiler.compile_file_to_ast(path, &[])?;
    let map = file_compiler.take_source_map().unwrap_or_default();
    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
    let strict = strict_effects_enabled();
    let module = with_compiler_stack(ast.source_lines.clone(), || {
        compile_ast_to_module_with_effect_mode_inner(
            &mut ast,
            module_name,
            None,
            strict,
            PassPipeline::Debug,
        )
    })?;
    Ok((module, map))
}

/// Which pass pipeline runs after lowering.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PassPipeline {
    Standard,
    /// No inlining, DCE or unrolling, so every source function keeps its
    /// frame; line positions are re-attached after the passes.
    Debug,
    /// Only the passes that can refuse a program: for an editor, which wants
    /// to know what is wrong and builds nothing.
    Check,
}

fn run_checking_passes(ir: &mut IrModule) -> Result<(), Error> {
    use crate::pass::{
        CfgBorrowCheckerPass, DropElaborationPass, ExhaustivePass, MonoPass, PassManager,
        ShapeCheckPass,
    };
    let mut pm = PassManager::new();
    pm.add_pass(crate::pass::validate::ValidatePass);
    pm.add_pass(crate::pass::derive_ops::DeriveOpsPass);
    pm.add_pass(crate::pass::type_infer::TypeInferPass);
    pm.add_pass(MonoPass);
    pm.add_pass(CfgBorrowCheckerPass);
    pm.add_pass(DropElaborationPass);
    pm.add_pass(crate::pass::tape::TapePass);
    pm.add_pass(ShapeCheckPass);
    pm.add_pass(ExhaustivePass);
    pm.add_pass(crate::pass::async_lower::AsyncLowerPass);
    pm.run(ir).map_err(|(_, e)| Error::Pass(e))
}

fn run_debug_passes(ir: &mut IrModule) -> Result<(), Error> {
    use crate::pass::type_infer::TypeInferPass;
    use crate::pass::validate::ValidatePass;
    use crate::pass::{
        ConstFoldPass, CopyPropPass, ExhaustivePass, FramePoolScopePass, GcAnnotatePass,
        OpExpandPass, PassManager, ShapeCheckPass, StrengthReducePass,
    };
    let mut pm = PassManager::new();
    pm.add_pass(ValidatePass);
    pm.add_pass(crate::pass::CfgBorrowCheckerPass);
    pm.add_pass(crate::pass::DropElaborationPass);
    pm.add_pass(crate::pass::derive_ops::DeriveOpsPass);
    pm.add_pass(TypeInferPass);
    pm.add_pass(crate::pass::tape::TapePass);
    pm.add_pass(ConstFoldPass);
    pm.add_pass(StrengthReducePass);
    pm.add_pass(CopyPropPass);
    pm.add_pass(OpExpandPass);
    // Nothing is moved out of loops: a debugger stopped on a line of the body
    // before the loop had begun, where its variables were not there yet.
    pm.add_pass(crate::pass::tail_call::TailCallPass);
    pm.add_pass(ExhaustivePass);
    pm.add_pass(ShapeCheckPass);
    pm.add_pass(GcAnnotatePass);
    pm.add_pass(crate::pass::gc_annotate::DebugLocalLifetimes);
    pm.add_pass(FramePoolScopePass);
    pm.add_pass(crate::pass::async_lower::AsyncLowerPass);
    // The passes above rewrite (constant folding, copy
    // propagation) and insert (GC annotation) instructions, which leaves
    // index-keyed positions stale. Capture line positions now and re-attach
    // them afterwards so native debug line tables match the source.
    let lines = crate::ir::function::LineSnapshot::capture(ir.functions());
    pm.run(ir).map_err(|(_, e)| Error::Pass(e))?;
    lines.restore(&mut ir.functions);
    Ok(())
}

/// Source-level checks before lowering: `val` reassignment,
/// unknown type names, `if` without `else` as a value, and missing returns.
/// (Borrow & move checking is performed at the IR/CFG level by `CfgBorrowCheckerPass`.)
fn run_ast_checks(
    ast_module: &crate::parser::ast::AstModule,
    warnings: &mut Vec<String>,
) -> Result<(), Error> {
    use crate::error::LowerError;
    let mut bindings = crate::pass::binding_checker::BindingChecker::new(ast_module);
    bindings.check_module(ast_module);
    warnings.extend(bindings.warnings.iter().filter_map(render_warning));
    let mut errors: Vec<LowerError> = bindings
        .errors
        .into_iter()
        .map(|(code, diag)| LowerError::rich(code, diag))
        .collect();
    match errors.len() {
        0 => Ok(()),
        1 => Err(Error::Lower(errors.pop().expect("one error"))),
        _ => Err(Error::Lower(LowerError::Multiple(errors))),
    }
}

/// A warning as it is printed, with its line in the program. `None` for one
/// about the standard library, which the program's author cannot act on.
fn render_warning(warning: &crate::diagnostics::Diagnostic) -> Option<String> {
    let at = warning.spans.iter().find(|s| s.is_primary)?.start;
    PENDING_SOURCE.with(|p| {
        let source = p.borrow();
        let Some(source) = source.as_ref() else {
            let code = warning.code.as_deref().unwrap_or_default();
            return Some(format!("warning[{code}]: {}", warning.message));
        };
        let (index, _, _) = source.locate(at)?;
        let file = &source.files[index];
        let mut local = warning.clone();
        local
            .spans
            .retain(|s| s.start >= file.base && s.end <= file.base + file.len);
        for span in &mut local.spans {
            span.start -= file.base;
            span.end -= file.base;
        }
        let shown = local.render(file.text.as_deref()?, Some(&file.name), false);
        Some(shown.trim_end().to_owned())
    })
}

/// Evaluates a pre-built `IrModule` without re-running passes.
///
/// Finds the first zero-argument function and executes it via the native LLVM
/// pipeline, capturing stdout.
pub fn eval_ir_module(module: &IrModule) -> Result<String, Error> {
    eval_ir_module_internal(module, 0, 0)
}

/// `max_steps` / `max_depth` of 0 mean "use the defaults".
fn eval_ir_module_internal(
    module: &IrModule,
    max_steps: usize,
    max_depth: usize,
) -> Result<String, Error> {
    crate::security::validate_module_ffi(&module.extern_fns)
        .map_err(|e| Error::Interp(crate::error::InterpError::SecurityViolation(e)))?;
    // Opt-in shortcut: skip building a native binary altogether. Compiling and
    // linking one program per evaluation dominates test-suite runtime, and the
    // interpreter produces the same answer, so a suite can trade native coverage
    // for a very large speedup.
    if codegen::build::force_interpreter() {
        return interpret_module_for_eval(module, max_steps, max_depth);
    }
    // Native first. The interpreter answers only when there is no native
    // toolchain at all, and says so: a native build or run that fails is a
    // result, not something to retry elsewhere. Falling back on every failure
    // let a native-only crash pass whenever the interpreter got it right.
    // `IRIS_INTERP_FALLBACK=1` restores the old retry.
    match codegen::execute_binary_for_eval(module) {
        Ok(s) => Ok(s),
        Err(crate::error::CodegenError::ToolchainMissing { detail }) => {
            eprintln!(
                "note: no native toolchain ({detail}); running in the interpreter instead. \
                 `iris doctor` shows how to install one."
            );
            interpret_module_for_eval(module, max_steps, max_depth)
        }
        Err(e) if interp_fallback_requested() => {
            eprintln!(
                "note: {e}; IRIS_INTERP_FALLBACK is set, so running in the interpreter instead"
            );
            interpret_module_for_eval(module, max_steps, max_depth)
        }
        Err(e) => Err(Error::Codegen(e)),
    }
}

/// `IRIS_INTERP_FALLBACK=1`: rerun in the interpreter whenever the native
/// build or run fails (the behaviour before 2026-10-20).
fn interp_fallback_requested() -> bool {
    matches!(
        std::env::var("IRIS_INTERP_FALLBACK").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Use the same entry point for native evaluation, interpretation and CLI status.
pub(crate) fn eval_entry(module: &IrModule) -> Option<&crate::ir::function::IrFunction> {
    module
        .functions()
        .iter()
        .find(|f| f.name == "main" && f.params.is_empty())
        .or_else(|| module.functions().iter().find(|f| f.params.is_empty()))
}

/// Evaluate a file for the CLI. Only an integer result can set the exit code.
/// Printed numbers and numeric strings are ordinary output.
#[doc(hidden)]
pub fn eval_file_with_status(
    path: &std::path::Path,
    max_steps: usize,
    max_depth: usize,
    dump_ir_after: Option<&str>,
) -> Result<(String, i32), Error> {
    let module = compile_program_to_module(path, dump_ir_after)?;
    let integer_result = eval_entry(&module).is_some_and(
        |entry| matches!(entry.return_ty, crate::ir::types::IrType::Scalar(t) if t.is_integer()),
    );
    let output = with_compiler_stack(module.source.clone(), || {
        eval_ir_module_internal(&module, max_steps, max_depth)
    })?;
    let mut status = 0;
    if integer_result {
        if let Some(Ok(code)) = output
            .lines()
            .last()
            .map(|line| line.trim().parse::<i128>())
        {
            // A nonzero multiple of 256 must not silently become success.
            if code != 0 {
                status = (code.rem_euclid(256) as i32).max(1);
            }
        }
    }
    Ok((output, status))
}

/// Interpret a module's entry function for `--emit eval`.
///
/// Reproduces the native path's output shape exactly — printed lines first, then
/// the returned value(s) — so callers cannot tell which path ran. Previously this
/// returned only the return value, silently discarding everything the program
/// printed.
fn interpret_module_for_eval(
    module: &IrModule,
    max_steps: usize,
    max_depth: usize,
) -> Result<String, Error> {
    use crate::pass::derive_ops::{shown_result, ShownResult};
    let shown = shown_result(module).ok_or_else(|| {
        Error::Codegen(crate::error::CodegenError::Unsupported {
            backend: "native".into(),
            detail: "no zero-argument function found for eval".into(),
        })
    })?;
    let (func, print_result) = match shown {
        ShownResult::Value(func) => (func, true),
        ShownResult::Nothing(func) => (func, false),
    };
    let opts = crate::interp::InterpOptions {
        max_steps: if max_steps == 0 {
            10_000_000
        } else {
            max_steps
        },
        // Honour the caller's limit, and default it to something the stack can
        // actually take.
        //
        // This was hardcoded to 5_000 while the interpreter overflows its
        // 64 MiB stack at roughly 350 frames — about 190 KB of Rust stack per
        // IRIS call. The guard could therefore never fire: deep recursion
        // aborted the whole process with STATUS_STACK_OVERFLOW instead of
        // returning the "call depth exceeded" error that exists for exactly
        // this case. A crash where a diagnostic was already written.
        //
        // The safe depth depends on how much state each frame holds, so no
        // constant is right for every program; this is deliberately
        // conservative and `--max-depth` raises it. The real fix is to stop
        // consuming a Rust frame per IRIS frame — see known-issues #25.
        max_depth: if max_depth == 0 {
            INTERP_DEFAULT_MAX_DEPTH
        } else {
            max_depth
        },
    };
    let (result, printed) =
        crate::interp::eval_function_in_module_opts_capturing(module, func, &[], opts);
    let vals = match result {
        Ok(vals) => vals,
        Err(e) => {
            // What the program printed before it failed is still its output,
            // as a native program's is; it used to be dropped with the error.
            use std::io::Write;
            print!("{printed}");
            let _ = std::io::stdout().flush();
            return Err(Error::Interp(e));
        }
    };
    // `printed` already ends each line with a newline, so the return value lands
    // on its own line, matching the native binary's stdout.
    let mut out = printed;
    out.push_str(
        &vals
            .into_iter()
            .filter(|_| print_result)
            .map(|v| match v {
                // Render a returned string bare, exactly as `print` does. The
                // `Display` impl quotes strings, and a native binary never emits
                // those quotes, so using it here made every str-returning
                // program disagree between the two paths.
                crate::interp::IrValue::Str(s) => s,
                other => format!("{}", other),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    );
    // Terminate the last line. A native binary's final `print` emits its own
    // newline, so its stdout always ends with one; this path did not, and the
    // two therefore differed by a single byte on *every* program that returns a
    // value. The backend-agreement gate reported the whole corpus as divergent
    // for that reason -- the same shape of finding as the `iris_codegen:` lines
    // on stdout (#62), and the reason this function's contract is "callers
    // cannot tell which path ran".
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Parse source text with full error recovery, printing all errors to stderr
/// and returning the first as `Error::Parse`. Used by all in-memory compile paths.
pub(crate) fn parse_recovering(source: &str) -> Result<crate::parser::ast::AstModule, Error> {
    use crate::parser::parse::Parser;
    let pp = crate::preprocessor::Preprocessor::new();
    let processed = pp
        .process_full(source, "<source>")
        .map_err(Error::Preprocessor)?;
    let tokens = processed.tokenize()?;
    let source = processed.text;
    let mut parser = Parser::new(&tokens);
    let (module, errors) = parser.parse_module_recovering();
    if errors.is_empty() {
        return Ok(module);
    }
    // Every independent error travels in the result; the caller renders them.
    // Printing here put raw, unlocated copies on stderr ahead of the rendered
    // diagnostic -- and into the language server's and JSON output.
    let errors = crate::parser::hints::improve(&source, &tokens, errors);
    Err(Error::Parse(
        crate::error::ParseError::collect(errors).expect("errors is non-empty, checked above"),
    ))
}

/// Compiles an IRIS source string through the full pipeline.
///
/// Returns the emitted output as a `String`, or an `Error` if any
/// stage fails. The pipeline aborts at the first error.
pub fn compile(source: &str, module_name: &str, emit: EmitKind) -> Result<String, Error> {
    let mut ast_module = parse_recovering(source)?;
    compile_ast(&mut ast_module, module_name, emit, 1_000_000, 0, None)
}

/// Compiles an IRIS source string and also returns dead-variable warnings.
///
/// Returns `(output, warnings)` on success, or an `Error` on failure.
pub fn compile_with_warnings(
    source: &str,
    module_name: &str,
    emit: EmitKind,
) -> Result<(String, Vec<IrWarning>), Error> {
    let mut ast_module = parse_recovering(source)?;
    let warnings = pass::find_unused_vars(&ast_module);
    let output = compile_ast(&mut ast_module, module_name, emit, 1_000_000, 0, None)?;
    Ok((output, warnings))
}

/// Like [`compile`] but with legacy execution guardrails for interpreter-based
/// tooling. Native outputs ignore `max_steps` and `max_depth`.
pub fn compile_with_opts(
    source: &str,
    module_name: &str,
    emit: EmitKind,
    max_steps: usize,
    max_depth: usize,
) -> Result<String, Error> {
    let mut ast_module = parse_recovering(source)?;
    compile_ast(
        &mut ast_module,
        module_name,
        emit,
        max_steps,
        max_depth,
        None,
    )
}

/// Compiles an IRIS source string and on error returns a human-readable
/// diagnostic with source context (line number, source excerpt, caret pointer).
///
/// On success returns `Ok(output)`.  On failure returns `Err(diagnostic_string)`
/// instead of a structured `Error`, making it easy to display to end-users.
pub fn compile_with_diagnostics(
    source: &str,
    module_name: &str,
    emit: EmitKind,
) -> Result<String, String> {
    compile(source, module_name, emit).map_err(|e| diagnostics::render_error(source, &e))
}

/// Compiles an `.iris` file from disk, resolving all `bring` declarations
/// relative to the file's directory (and optional extra search paths).
///
/// Uses `FileCompiler` from `src/compiler.rs` internally.
pub fn compile_file(path: &std::path::Path, emit: EmitKind) -> Result<String, Error> {
    compile_file_with_full_opts(path, emit, 1_000_000, 0, None)
}

/// Compiles an `.iris` file with bring resolution, using the provided `source`
/// text for the main file instead of reading it from disk.  Brings are still
/// resolved from disk relative to `file_path`'s directory.
pub fn compile_file_text(
    source: &str,
    file_path: &std::path::Path,
    emit: EmitKind,
) -> Result<String, Error> {
    let mut main_ast =
        compiler::FileCompiler::new().compile_file_to_ast_with_text(file_path, source, &[])?;
    let module_name = file_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main");
    compile_ast(&mut main_ast, module_name, emit, 1_000_000, 0, None)
}

/// What `examine` found in a program.
#[derive(Default)]
pub(crate) struct Examined {
    pub error: Option<Error>,
    pub findings: crate::lower::typeck::Findings,
    /// Whether the program came as far as the check of its types.
    pub typed: bool,
}

/// Checks `source` for the language server and builds nothing. `path` is the file that the text
/// belongs to, if it has one: the files it brings are found from there. A program with type errors
/// still has the types of the names that are right.
pub(crate) fn examine(source: &str, path: Option<&std::path::Path>) -> Examined {
    let read = || {
        let files = compiler::FileCompiler::new();
        let ast = match path {
            Some(path) => files.compile_file_to_ast_with_text(path, source, &[]),
            None => files.compile_source_stdlib_only_to_ast(source, "main"),
        };
        ast.map(|ast| (files, ast))
    };
    let failed = |error| Examined {
        error: Some(error),
        ..Examined::default()
    };
    let (files, mut ast) = match read() {
        Ok(read) => read,
        Err(e) => return failed(e),
    };
    // As for a program that is run: what the library has and nobody mentions can wait.
    if files.leave_out_unused_library(&mut ast) {
        ast.is_trial = true;
        let found = examine_ast(&mut ast);
        if found.error.as_ref().is_none_or(stands_without_library) {
            return found;
        }
        ast = match read() {
            Ok((_, ast)) => ast,
            Err(e) => return failed(e),
        };
    }
    examine_ast(&mut ast)
}

fn examine_ast(ast: &mut crate::parser::ast::AstModule) -> Examined {
    with_compiler_stack(ast.source_lines.clone(), || {
        let mut error = None;
        let findings = crate::lower::typeck::findings_of(|| {
            let strict = strict_effects_enabled();
            let pipeline = PassPipeline::Check;
            let compiled =
                compile_ast_to_module_with_effect_mode_inner(ast, "main", None, strict, pipeline);
            error = compiled.err();
        });
        Examined {
            error,
            typed: findings.is_some(),
            findings: findings.unwrap_or_default(),
        }
    })
}

/// Whether `error` would be the same with the whole library: it is not about a name that is not
/// there, for which the library may have a likely one.
fn stands_without_library(error: &Error) -> bool {
    let about_names = ["E0100", "E0111", "E0115", "E0117"];
    crate::diagnostics::error_to_diagnostics(error)
        .iter()
        .all(|d| {
            d.code
                .as_deref()
                .is_some_and(|code| !about_names.contains(&code))
        })
}

thread_local! {
    /// The main file of the compile in progress: set by the file entry points,
    /// taken by the module they produce, so native code can report a runtime
    /// error at `file:line:col`. Taken, not read, so a later compile of a
    /// string never inherits another file's lines.
    static PENDING_SOURCE: std::cell::RefCell<Option<std::sync::Arc<crate::ir::module::SourceLines>>> =
        const { std::cell::RefCell::new(None) };
}

/// The files of the compile of `path` just finished, from its source map.
fn take_pending_source() -> Option<std::sync::Arc<crate::ir::module::SourceLines>> {
    PENDING_SOURCE.with(|p| p.borrow_mut().take())
}

/// Adds a text that the compiler wrote itself to the files of the compile in
/// progress, and gives the offset of its first byte. A failure in it is
/// reported as one in the standard library is.
pub(crate) fn note_generated_source(name: &str, text: &str) -> u32 {
    use crate::ir::module::{SourceFileLines, SourceLines};
    PENDING_SOURCE.with(|p| {
        let mut pending = p.borrow_mut();
        let mut files = match pending.as_ref() {
            Some(lines) => lines.files.clone(),
            None => Vec::new(),
        };
        let after = files.iter().map(|f| f.base + f.len + 1).max();
        let base = after.unwrap_or(1 << 28);
        files.push(SourceFileLines::new(name, base, text, false));
        *pending = Some(std::sync::Arc::new(SourceLines::from_files(files)));
        base
    })
}

/// True if `byte` falls inside an un-reported (`<stdlib>`) source file of the
/// compile currently in progress.
pub(crate) fn is_pending_source_stdlib(byte: u32) -> bool {
    PENDING_SOURCE.with(|p| {
        let borrow = p.borrow();
        let Some(lines) = borrow.as_ref() else {
            return false;
        };
        let Some(idx) = lines.files.iter().rposition(|f| f.base <= byte) else {
            return false;
        };
        !lines.files[idx].reported
    })
}

/// Like [`compile_file`] but returns the merged `IrModule` for further processing.
pub fn compile_file_to_module(path: &std::path::Path) -> Result<IrModule, Error> {
    let mut main_ast = compiler::FileCompiler::new().compile_file_to_ast(path, &[])?;
    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
    compile_ast_to_module(&mut main_ast, module_name, None)
}

/// Compile an `.iris` file with bring resolution and request-local strict
/// effect checking. This is the file-based entry point used by governed
/// evolution so imported AIS/ML code is checked under the same policy.
pub fn compile_file_to_module_strict(path: &std::path::Path) -> Result<IrModule, Error> {
    let mut main_ast = compiler::FileCompiler::new().compile_file_to_ast(path, &[])?;
    main_ast.carries_state = true;
    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
    compile_ast_to_module_with_effect_mode(&mut main_ast, module_name, None, true)
}

/// Like [`compile_file`] but passes through all options including `dump_ir_after`.
pub fn compile_file_with_full_opts(
    path: &std::path::Path,
    emit: EmitKind,
    max_steps: usize,
    max_depth: usize,
    dump_ir_after: Option<&str>,
) -> Result<String, Error> {
    let mut main_ast = compiler::FileCompiler::new().compile_file_to_ast(path, &[])?;
    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
    compile_ast(
        &mut main_ast,
        module_name,
        emit,
        max_steps,
        max_depth,
        dump_ir_after,
    )
}

/// Compiles a file that is run or checked, not used as a library: the module
/// may lack functions of the standard library that the program cannot use.
/// A program that brings `std.ui` compiles in about half of the time.
pub fn compile_program_to_module(
    path: &std::path::Path,
    dump_ir_after: Option<&str>,
) -> Result<IrModule, Error> {
    let started = std::time::Instant::now();
    let compiler = compiler::FileCompiler::new();
    let mut ast = compiler.compile_file_to_ast(path, &[])?;
    codegen::build::report_step("read and parsed the files", started);
    if dump_ir_after.is_none() && compiler.leave_out_unused_library(&mut ast) {
        let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
        ast.is_trial = true;
        if let Ok(module) = compile_ast_to_module(&mut ast, module_name, None) {
            return Ok(module);
        }
        // Only with the whole library is an error certain, and does it name
        // everything that may have been meant.
    }
    drop(ast);
    compile_file_to_module_with_opts(path, dump_ir_after)
}

/// Like [`compile_file_to_module`] but passes through `dump_ir_after`.
pub fn compile_file_to_module_with_opts(
    path: &std::path::Path,
    dump_ir_after: Option<&str>,
) -> Result<IrModule, Error> {
    let started = std::time::Instant::now();
    let mut main_ast = compiler::FileCompiler::new().compile_file_to_ast(path, &[])?;
    codegen::build::report_step("read and parsed the files", started);
    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("main");
    compile_ast_to_module(&mut main_ast, module_name, dump_ir_after)
}

/// Like [`compile_with_opts`] but also supports `--dump-ir-after`.
pub fn compile_with_full_opts(
    source: &str,
    module_name: &str,
    emit: EmitKind,
    max_steps: usize,
    max_depth: usize,
    dump_ir_after: Option<&str>,
) -> Result<String, Error> {
    let mut ast_module = parse_recovering(source)?;
    compile_ast(
        &mut ast_module,
        module_name,
        emit,
        max_steps,
        max_depth,
        dump_ir_after,
    )
}
