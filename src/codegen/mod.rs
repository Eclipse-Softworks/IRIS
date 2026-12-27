pub mod app_bundle;
mod array_lanes;
mod borrowed_reads;
pub mod build;
pub mod cuda;
pub(crate) mod debug_info;
pub mod embedded;
mod field_writes;
pub mod graph_printer;
pub mod helpers;
pub mod hot_swap;
pub mod ir_serial;
pub mod jit;
pub mod llvm_c_api;
pub mod llvm_ir;
mod llvm_opt_passes;
pub mod llvm_orc;
mod llvm_runtime_decls;
// `llvm_native` (inkwell in-process backend) was removed in 1.0.0-rc1.
//
// It was gated behind a `native-llvm` feature pinned to LLVM 14, which no CI job
// ever built and which could not build against any supported LLVM: llvm-sys needs
// llvm-config plus the full static library set. Its purpose — emitting objects
// without clang — is served by `llvm_c_api`, which loads LLVM-C at runtime and
// needs no version pinning or static linking.
//
// The source remains in git history if it is ever revived.

pub mod onnx;
pub mod onnx_binary;
mod packed_choices;
pub(crate) mod parts;
pub mod pgo;
pub mod printer;
pub mod python_ext;
pub mod shared_lib;
pub mod simd;
mod tape_regions;
pub mod tensorrt;

pub use build::{
    build_binary, build_binary_for_eval, build_binary_for_eval_with_target,
    build_binary_with_options, build_binary_with_security_and_options, build_binary_with_target,
    emit_binary_ir, execute_binary_for_eval, execute_binary_for_eval_with_target, runtime_c_source,
    runtime_h_source, NativeBuildOptions,
};
pub use cuda::{emit_cuda, emit_cuda_ptx};
pub use graph_printer::emit_graph_text;
pub use ir_serial::{deserialize_module, serialize_module};
pub use jit::emit_jit;
pub use llvm_ir::{
    emit_llvm_ir, emit_llvm_ir_with_target, native_target_triple, target_data_layout,
    target_preset_to_triple,
};
pub use onnx::emit_onnx_text;
pub use onnx_binary::emit_onnx_binary;
pub use pgo::{emit_pgo_instrument, emit_pgo_optimize};
pub use printer::emit_ir_text;
pub use python_ext::emit_python_ext;
pub use shared_lib::{build_shared_lib, emit_shared_lib_shim};
pub use simd::emit_simd;
pub use tensorrt::build_engine as build_tensorrt_engine;

use crate::error::CodegenError;
