//! HIR → IR lowering.
//!
//! The HIR (src/hir) is built from the parser's AST after the AST passes: it
//! resolves every value name and registers every expression, then the source
//! checker types it and its report is absorbed into it. THIR (src/thir) is
//! built from the HIR after the checker and owns the typed, desugared tree.
//! Lowering reads solved `-> Infer` returns from the HIR and type hints from
//! THIR (the HIR is a fallback only for lowering-synthesized spans), and it
//! consumes THIR's record field indices, map key/value types, and
//! tuple-destructuring shape. The body walk still pattern-matches the AST for
//! control flow and the remaining forms, so types flow downhill into the CFG
//! without being re-derived from it.
//!
//! The lowerer walks the checked AST (the HIR's node storage) and constructs
//! an `IrModule` using `IrFunctionBuilder`. Each function is lowered
//! independently. Variable bindings are tracked in a lexical scope map
//! (name → ValueId).
//!
//! Type propagation: for scalar operations where operand types are fully known
//! at construction time, the concrete type is used immediately, and `IrType`
//! has no "unknown" variant: nothing lowers to an untyped value (§4.2).

mod array_args;
mod calls;
mod captures;
mod constants;
mod control;
mod coverage;
mod dotted;
mod errors;
mod flows;
mod generics;
pub mod graph;
mod handlers;
pub(crate) mod hints;
mod impls;
mod instances;
pub mod ir_from_graph;
mod list_builtins;
mod list_hofs;
mod loops;
mod lost_writes;
mod ml_builtins;
pub(crate) mod mono;
mod operands;
mod ordering;
pub(crate) mod patterns;
mod placed;
mod ranges;
mod rebound;
mod recursive;
mod runtime_params;
mod slope;
mod static_asserts;
mod taped;
mod thir_bridge;
mod thir_expr;
pub(crate) mod typeck;
mod types;
pub use self::generics::{
    collect_generic_apps_in_block, collect_generic_apps_in_expr, collect_generic_apps_in_stmt,
    collect_generic_apps_in_type,
};
use self::generics::{
    extract_from_ast_type, infer_generic_fn_subs, lower_function_with_generics,
    lower_function_with_generics_and_subs, mangle_param_list, split_generic_param_names,
};
use self::types::{
    assignable, ast_attr_to_ir_attr, const_arg_usize, derive_einsum_result_type,
    eval_const_usize_expr, fill_trait_object_methods, lower_binop, names_own_type, op_trait_method,
    parse_mangled_type, part_type, resolve_enum_refs, returns_a_value, same_constructor,
    type_name_to_ir_type,
};
pub(crate) use self::types::{is_inferred_return, resolve_concrete_field, resolve_mangled_struct};
pub use self::types::{
    lower_type, lower_type_with_structs, resolve_ast_type_with_subs, substitute_ast_type,
    substitute_ast_type_with_consts,
};
pub use graph::lower_model;
pub use ir_from_graph::lower_graph_to_ir;
pub(crate) use types::{mangle_ir_type, type_names};

use self::control::Code;
use self::dotted::judge_method_of;
pub(crate) use self::errors::binop_mismatch_diag;
use self::errors::{
    binop_mismatch, binop_mismatch_thir, builtin_arity_error, method_on_builtin_type,
    method_on_builtin_type_thir, no_such_field, not_indexable, signature_of, type_not_lowerable,
    undetermined_return, unknown_impl_type,
};
pub(crate) use self::errors::{
    container_arg_diag, deque_arg_diag, list_arg_diag, list_builtin_need, list_sort_diag,
    map_keys_diag, ElemNeed,
};
use self::rebound::{
    find_captured_mutation, find_captured_mutation_thir, find_rebound_vars,
    find_rebound_vars_thir_block, MutBorrows, Stmts,
};
pub(crate) use self::runtime_params::{
    runtime_arg_diag, runtime_arity_diag, runtime_builtin_params, runtime_signature, type_of_name,
    RtParam, RtSig,
};
use self::thir_bridge::{
    get_qualified_enum_name, get_qualified_enum_name_thir, synth_marker_at, synth_marker_thir_expr,
    thir_block_migratable, thir_expr_migratable, thir_matches_ast, thir_to_ast, SynthMarker,
    IN_THIR_LOWER, SYNTH_MARK,
};

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

pub(super) fn is_move_type_with_defs(
    ty: &IrType,
    enum_defs: &crate::ir::types::EnumVariantDefs,
    copy_structs: &std::collections::HashSet<String>,
    in_stdlib: bool,
) -> bool {
    // These runtime handles explicitly allow multiple owners. The RC layer
    // retains each handle. Their payloads still follow normal move rules.
    if matches!(
        ty,
        IrType::Chan(_)
            | IrType::Atomic(_)
            | IrType::Mutex(_)
            | IrType::TaskGroup
            | IrType::Task(_)
    ) {
        return false;
    }
    !in_stdlib && !ty.is_copy_type_with_defs(Some(enum_defs), Some(copy_structs))
}

pub(super) fn is_shared_ref_ast_ty(ty: &crate::parser::ast::AstType) -> bool {
    matches!(
        ty,
        crate::parser::ast::AstType::Ref(inner, _)
            if !matches!(inner.as_ref(), crate::parser::ast::AstType::Slice(..))
    )
}

pub(super) fn is_mut_ref_ast_ty(ty: &crate::parser::ast::AstType) -> bool {
    matches!(
        ty,
        crate::parser::ast::AstType::RefMut(inner, _)
            if !matches!(inner.as_ref(), crate::parser::ast::AstType::Slice(..))
    )
}

/// Runtime builtins lowered to a call of the C runtime: the runtime's name
/// for each, and the type it returns. Shared by lowering and the source
/// type checker, so the two cannot disagree about a builtin's result.
pub(crate) fn runtime_builtin(name: &str) -> Option<(&'static str, IrType)> {
    match name {
        // HTTP
        "http_get" => Some(("http_get", IrType::Str)),
        "http_post" => Some(("http_post", IrType::Str)),
        // JSON (json_parse is in stdlib; json_stringify is a new builtin)
        "json_stringify" => Some(("json_stringify", IrType::Str)),
        // Regex
        "regex_match" => Some(("regex_match", IrType::Scalar(DType::Bool))),
        "regex_find_all" => Some(("regex_find_all", IrType::List(Box::new(IrType::Str)))),
        "regex_replace" => Some(("regex_replace", IrType::Str)),
        "regex_replace_all" => Some(("regex_replace_all", IrType::Str)),
        // DateTime
        "datetime_now" => Some(("datetime_now", IrType::Str)),
        "datetime_timestamp" => Some(("datetime_timestamp", IrType::Scalar(DType::F64))),
        "datetime_format" => Some(("datetime_format", IrType::Str)),
        // OS / Path (path_exists is in stdlib fs.iris)
        "cwd" => Some(("cwd", IrType::Str)),
        "db_error" => Some(("db_error", IrType::Str)),
        "list_dir" => Some(("listdir", IrType::List(Box::new(IrType::Str)))),
        "path_join" => Some(("path_join", IrType::Str)),
        "mkdir" => Some(("mkdir", IrType::Scalar(DType::Bool))),
        "remove_file" => Some(("remove_file", IrType::Scalar(DType::Bool))),
        // Type introspection
        "type_of" => Some(("type_of", IrType::Str)),
        // Random
        "random" => Some(("random", IrType::Scalar(DType::F64))),
        "random_range" => Some(("random_range", IrType::Scalar(DType::I64))),
        // Seeding. `seed(n)` returns n so a run can log the seed it
        // used; `random_seed()` reports the seed in effect, generating
        // one if none was set. Together they make an evolved system
        // reproducible -- print the seed, feed it back, get the same
        // system. Without that, a self-evolving program cannot be
        // audited or replayed after a failure.
        "seed" => Some(("seed", IrType::Scalar(DType::I64))),
        "random_seed" => Some(("random_seed", IrType::Scalar(DType::I64))),
        // Hashing / Encoding
        "hash" => Some(("hash", IrType::Scalar(DType::I64))),
        "base64_encode" => Some(("base64_encode", IrType::Str)),
        "base64_decode" => Some(("base64_decode", IrType::Str)),
        // String extras
        "char_at" => Some(("char_at", IrType::Str)),
        "str_reverse" => Some(("str_reverse", IrType::Str)),

        // ── Phase 105: Async/Concurrency extensions ──
        "chan_len" => Some(("chan_len", IrType::Scalar(DType::I64))),
        "select" => Some(("select", IrType::Scalar(DType::I64))),
        "timeout" => Some(("timeout", IrType::Scalar(DType::Bool))),
        "thread_count" => Some(("thread_count", IrType::Scalar(DType::I64))),
        "clock_us" => Some(("clock_us", IrType::Scalar(DType::I64))),
        // `par_map`, `weak_ref` and `async_recv` take their result types from
        // their arguments: each has its own lowering, not an entry here.

        // ── Phase 105: Deque (double-ended queue) ──
        "deque_new" => Some((
            "deque_new",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "deque_push_front" => Some((
            "deque_push_front",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "deque_push_back" => Some((
            "deque_push_back",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "deque_pop_front" => Some(("deque_pop_front", IrType::Scalar(DType::I64))),
        "deque_pop_back" => Some(("deque_pop_back", IrType::Scalar(DType::I64))),
        "deque_len" => Some(("deque_len", IrType::Scalar(DType::I64))),
        "deque_front" => Some(("deque_front", IrType::Scalar(DType::I64))),
        "deque_back" => Some(("deque_back", IrType::Scalar(DType::I64))),

        // ── Phase 105: Sorted collection helpers ──
        "sorted_keys" => Some(("sorted_keys", IrType::List(Box::new(IrType::Str)))),

        // ── Phase 105: BitSet ──
        "bitset_new" => Some((
            "bitset_new",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "bitset_set" => Some((
            "bitset_set",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "bitset_get" => Some(("bitset_get", IrType::Scalar(DType::Bool))),
        "bitset_count" => Some(("bitset_count", IrType::Scalar(DType::I64))),
        "bitset_clear" => Some((
            "bitset_clear",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),

        // ── Phase 105: FFI (dynamic library loading) ──
        "ffi_open" => Some(("ffi_open", IrType::Scalar(DType::I64))),
        "ffi_call" => Some(("ffi_call", IrType::Scalar(DType::I64))),
        "ffi_close" => Some(("ffi_close", IrType::Scalar(DType::Bool))),

        // ── Phase 106: Expanded FFI — C / Python / Rust ──
        // C FFI with typed arguments
        "ffi_call_i64" => Some(("ffi_call_i64", IrType::Scalar(DType::I64))),
        "ffi_call_f64" => Some(("ffi_call_f64", IrType::Scalar(DType::F64))),
        "ffi_call_str" => Some(("ffi_call_str", IrType::Str)),
        "ffi_call_void" => Some(("ffi_call_void", IrType::Scalar(DType::I64))),
        "ffi_call_args" => Some(("ffi_call_args", IrType::Scalar(DType::I64))),
        "ffi_has" => Some(("ffi_has", IrType::Scalar(DType::Bool))),
        "ffi_call_cell" => Some(("ffi_call_cell", IrType::Scalar(DType::I64))),
        // FFI out-parameter cells. A pointer fits in the int64 slot the
        // dispatcher already passes, so these need no new calling
        // convention — only a way for IRIS to own memory and name its
        // address. Without them every C function returning through a
        // pointer was unreachable.
        "ffi_out_new" => Some(("ffi_out_new", IrType::Scalar(DType::I64))),
        "ffi_out_free" => Some(("ffi_out_free", IrType::Scalar(DType::I64))),
        "ffi_out_len" => Some(("ffi_out_len", IrType::Scalar(DType::I64))),
        "ffi_out_get_f64" => Some(("ffi_out_get_f64", IrType::Scalar(DType::F64))),
        "ffi_out_get_i64" => Some(("ffi_out_get_i64", IrType::Scalar(DType::I64))),
        "ffi_out_get_i32" => Some(("ffi_out_get_i32_i64", IrType::Scalar(DType::I64))),
        "ffi_out_get_f32" => Some(("ffi_out_get_f32", IrType::Scalar(DType::F64))),
        "ffi_out_get_u8" => Some(("ffi_out_get_u8", IrType::Scalar(DType::I64))),
        "ffi_out_get_str" => Some(("ffi_out_get_str", IrType::Str)),
        "ffi_out_get_str_range" => Some(("ffi_out_get_str_range", IrType::Str)),
        "ffi_out_set_f64" => Some(("ffi_out_set_f64", IrType::Scalar(DType::I64))),
        "ffi_out_set_i64" => Some(("ffi_out_set_i64", IrType::Scalar(DType::I64))),
        "ffi_out_set_i32" => Some(("ffi_out_set_i32", IrType::Scalar(DType::I64))),
        "ffi_out_set_f32" => Some(("ffi_out_set_f32", IrType::Scalar(DType::I64))),
        "ffi_out_set_u8" => Some(("ffi_out_set_u8", IrType::Scalar(DType::I64))),
        "ffi_out_write_bytes" => Some(("ffi_out_write_bytes", IrType::Scalar(DType::I64))),
        // Python FFI
        "python_eval" => Some(("python_eval", IrType::Str)),
        "python_exec" => Some(("python_exec", IrType::Scalar(DType::I64))),
        "python_call" => Some(("python_call", IrType::Str)),
        "python_version" => Some(("python_version", IrType::Str)),
        // Rust FFI (cdylib — uses same dlopen mechanism as C)
        "rust_lib_open" => Some(("rust_lib_open", IrType::Scalar(DType::I64))),
        "rust_call_i64" => Some(("rust_call_i64", IrType::Scalar(DType::I64))),
        "rust_call_f64" => Some(("rust_call_f64", IrType::Scalar(DType::F64))),
        "rust_call_void" => Some(("rust_call_void", IrType::Scalar(DType::I64))),

        // ── Phase 105: OS / System (env, exec, pid) ──
        "env_get" => Some(("env_get", IrType::Str)),
        "env_set" => Some(("env_set", IrType::Scalar(DType::Bool))),
        "exit_code" => Some(("exit_code", IrType::Scalar(DType::I64))),
        "exec_cmd" => Some(("exec_cmd", IrType::Str)),
        "pid" => Some(("pid", IrType::Scalar(DType::I64))),

        // ── Phase 105: Crypto / UUID ──
        "uuid" => Some(("uuid", IrType::Str)),
        "sha256" => Some(("sha256", IrType::Str)),
        "hex_encode" => Some(("hex_encode", IrType::Str)),
        "hmac_sha256" => Some(("hmac_sha256", IrType::Str)),
        "hmac_sha256_verify" => Some(("hmac_sha256_verify", IrType::Scalar(DType::Bool))),
        "hkdf_sha256" => Some(("hkdf_sha256", IrType::Str)),
        "chacha20_poly1305_seal" => Some(("chacha20_poly1305_seal", IrType::Str)),
        "chacha20_poly1305_open" => Some(("chacha20_poly1305_open", IrType::Str)),
        "ed25519_keypair" => Some(("ed25519_keypair", IrType::Str)),
        "ed25519_sign" => Some(("ed25519_sign", IrType::Str)),
        "ed25519_verify" => Some(("ed25519_verify", IrType::Scalar(DType::Bool))),
        "csprng_hex" => Some(("csprng_hex", IrType::Str)),

        // ── File Stream API ──
        "file_open" => Some(("file_open", IrType::Scalar(DType::I64))),
        "file_close" => Some(("file_close", IrType::Scalar(DType::Bool))),
        "file_read" => Some(("file_read", IrType::Str)),
        "file_write" => Some(("file_write", IrType::Scalar(DType::Bool))),
        "hex_decode" => Some(("hex_decode", IrType::Str)),

        // ── Phase 105: String extras ──
        "str_pad_left" => Some(("str_pad_left", IrType::Str)),
        // What the parser writes for `{x:>8.2f}` in an f-string.
        "iris_fmt_fixed" => Some(("fmt_fixed", IrType::Str)),
        "iris_fmt_pad" => Some(("fmt_pad", IrType::Str)),
        "str_pad_right" => Some(("str_pad_right", IrType::Str)),
        "str_chars" => Some(("str_chars", IrType::List(Box::new(IrType::Str)))),
        "str_bytes" => Some((
            "str_bytes",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        // Binary-safe: every byte, NULs included; empty if unreadable.
        "file_read_bytes" => Some((
            "file_read_bytes",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        // What `std.buffer` is made of.
        "iris_input_bytes" => Some((
            "input_bytes",
            IrType::List(Box::new(IrType::Scalar(DType::U8))),
        )),
        "iris_output_bytes" => Some(("output_bytes", IrType::Scalar(DType::I64))),
        "iris_text_bytes" => Some((
            "text_bytes",
            IrType::List(Box::new(IrType::Scalar(DType::U8))),
        )),
        "iris_bytes_text" => Some(("bytes_text", IrType::Option(Box::new(IrType::Str)))),
        "str_count" => Some(("str_count", IrType::Scalar(DType::I64))),

        // ── Phase 105: Math constants and predicates ──
        "math_pi" => Some(("math_pi", IrType::Scalar(DType::F64))),
        "math_e" => Some(("math_e", IrType::Scalar(DType::F64))),
        "math_inf" => Some(("math_inf", IrType::Scalar(DType::F64))),
        "is_nan" => Some(("is_nan", IrType::Scalar(DType::Bool))),
        "is_inf" => Some(("is_inf", IrType::Scalar(DType::Bool))),

        // ── Phase 105: Functional list operations ──
        "list_map" => Some((
            "list_map",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_filter" => Some((
            "list_filter",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_reduce" => Some(("list_reduce", IrType::Scalar(DType::I64))),
        "list_any" => Some(("list_any", IrType::Scalar(DType::Bool))),
        "list_all" => Some(("list_all", IrType::Scalar(DType::Bool))),
        "list_zip" => Some((
            "list_zip",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_enumerate" => Some((
            "list_enumerate",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_flatten" => Some((
            "list_flatten",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_unique" => Some((
            "list_unique",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_reverse" => Some((
            "list_reverse",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_sorted" => Some((
            "list_sorted",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_sum" => Some(("list_sum", IrType::Scalar(DType::F64))),
        "list_min" => Some(("list_min", IrType::Scalar(DType::I64))),
        "list_max" => Some(("list_max", IrType::Scalar(DType::I64))),
        "list_index_of" => Some(("list_index_of", IrType::Scalar(DType::I64))),
        "list_count" => Some(("list_count", IrType::Scalar(DType::I64))),
        "list_take" => Some((
            "list_take",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),
        "list_drop" => Some((
            "list_drop",
            IrType::List(Box::new(IrType::Scalar(DType::I64))),
        )),

        // ── Terminal / Interactive Input ──
        "read_key" => Some(("read_key", IrType::Scalar(DType::I64))),
        "read_password" => Some(("read_password", IrType::Str)),
        "term_clear" => Some(("term_clear", IrType::Scalar(DType::I64))),
        "term_cursor" => Some(("term_cursor", IrType::Scalar(DType::I64))),
        "term_show_cursor" => Some(("term_show_cursor", IrType::Scalar(DType::I64))),
        "term_set_color" => Some(("term_set_color", IrType::Scalar(DType::I64))),
        "term_reset" => Some(("term_reset", IrType::Scalar(DType::I64))),
        "term_rows" => Some(("term_rows", IrType::Scalar(DType::I64))),
        "term_cols" => Some(("term_cols", IrType::Scalar(DType::I64))),

        // ── UDP Networking ──
        "udp_open" => Some(("udp_open", IrType::Scalar(DType::I64))),
        "udp_send" => Some(("udp_send_call", IrType::Scalar(DType::I64))),
        "udp_recv" => Some(("udp_recv", IrType::Str)),
        "udp_close" => Some(("udp_close_call", IrType::Scalar(DType::I64))),

        // ── HTTP extended ──
        "http_request" => Some(("http_request", IrType::Str)),
        "http_post_json" => Some(("http_post_json", IrType::Str)),

        // ── Weak references ──
        "weak_alive" => Some(("weak_alive", IrType::Scalar(DType::Bool))),

        // ── GC ──
        "gc_stats" => Some((
            "gc_stats_map",
            IrType::Map(Box::new(IrType::Str), Box::new(IrType::Scalar(DType::I64))),
        )),
        "gc_collect" => Some(("gc_collect_call", IrType::Scalar(DType::Bool))),

        // ── Map extras ──
        "map_entries" => Some(("map_entries", IrType::List(Box::new(IrType::Str)))),

        // ── Async tasks (see pass::async_lower) ──
        // Leaf tasks the executor completes itself; `await` them.
        "async_sleep" => Some((
            "async_sleep",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        "async_yield" => Some((
            "async_yield",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        // Completes when a socket can be read without blocking.
        "async_readable" => Some((
            "async_readable",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        // Completes when a socket can be written without blocking.
        "async_writable" => Some((
            "async_writable",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        "tcp_connect_async" => Some((
            "tcp_connect_async",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        "tcp_write_async" => Some((
            "tcp_write_async",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        "http_get_async" => Some(("http_get_async", IrType::Task(Box::new(IrType::Str)))),
        "task_done" => Some(("async_is_done", IrType::Scalar(DType::Bool))),
        // The index of the first of several tasks (or of a list of
        // tasks) to finish; checked below.
        "async_any" => Some((
            "async_any",
            IrType::Task(Box::new(IrType::Scalar(DType::I64))),
        )),
        "task_cancel" => Some(("async_cancel", IrType::Scalar(DType::I64))),
        "task_cancelled" => Some(("async_is_cancelled", IrType::Scalar(DType::Bool))),

        // Transaction status/depth use i64 for a stable native ABI.
        "transaction_begin" => Some(("transaction_begin", IrType::Scalar(DType::I64))),
        "transaction_commit" => Some(("transaction_commit", IrType::Scalar(DType::I64))),
        "transaction_rollback" => Some(("transaction_rollback", IrType::Scalar(DType::I64))),
        "transaction_depth" => Some(("transaction_depth", IrType::Scalar(DType::I64))),

        // Native differentiable tensors. Shape is runtime-owned; the
        // symbolic dimension keeps the value pointer-typed through IR.
        "dtensor" => Some((
            "tensor_from_lists",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_tape" => Some((
            "tensor_tape",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_add" => Some((
            "tensor_add",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_sub" => Some((
            "tensor_sub",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_mul" => Some((
            "tensor_mul",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_div" => Some((
            "tensor_div",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_matmul" => Some((
            "tensor_matmul",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_relu" => Some((
            "tensor_relu",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_sigmoid" => Some((
            "tensor_sigmoid",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_tanh" => Some((
            "tensor_tanh_act",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_sum" => Some((
            "tensor_sum_all",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_grad" => Some((
            "tensor_grad",
            IrType::Tensor {
                dtype: DType::F32,
                shape: crate::ir::types::Shape(vec![crate::ir::types::Dim::Symbolic("N".into())]),
            },
        )),
        "dtensor_backward" => Some(("tensor_backward", IrType::Scalar(DType::I64))),
        "dtensor_item" => Some(("tensor_item", IrType::Scalar(DType::F64))),
        "dtensor_to_list" => Some((
            "tensor_to_list",
            IrType::List(Box::new(IrType::Scalar(DType::F64))),
        )),

        // ── Reflection & Dynamic Evaluation ──
        "iris_eval" | "reflect_eval" => Some((
            "eval",
            IrType::ResultType(Box::new(IrType::Str), Box::new(IrType::Str)),
        )),
        "iris_eval_i64" | "reflect_eval_i64" => Some((
            "eval_i64",
            IrType::ResultType(Box::new(IrType::Scalar(DType::I64)), Box::new(IrType::Str)),
        )),
        "iris_validate" | "reflect_validate" => Some(("validate", IrType::Scalar(DType::Bool))),
        "iris_reflection_available" | "reflect_available" => {
            Some(("reflection_available", IrType::Scalar(DType::Bool)))
        }

        _ => None,
    }
}

thread_local! {
    /// Function names defined by the source currently being lowered.
    ///
    /// `fn_sigs` cannot answer "did the user write this?" because it is
    /// pre-populated with builtin return types (println, print, sleep_ms, ...)
    /// so call sites get concrete types. Deciding whether a definition shadows
    /// a builtin needs the set the *source* actually declares. See #15.
    static CURRENT_USER_FNS: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
    /// Every non-generic function's AST: what the checker reads to see what a
    /// function does with its parameters.
    static CURRENT_FN_ASTS: RefCell<HashMap<String, crate::parser::ast::AstFunction>> =
        RefCell::new(HashMap::new());
    /// Each `impl` method, by its lowered name (`Type__method`,
    /// `Trait__Type__method`): read by the checker only, to see what a
    /// method's body does to a parameter (#176).
    static CURRENT_METHOD_ASTS: RefCell<HashMap<String, crate::parser::ast::AstFunction>> =
        RefCell::new(HashMap::new());
    /// Each trait's methods as it declares them, by trait and name: the
    /// parameters a call through `dyn` or a type parameter's bound names.
    static CURRENT_TRAIT_METHODS: RefCell<HashMap<(String, String), crate::parser::ast::AstTraitMethod>> =
        RefCell::new(HashMap::new());
    /// The program's generic records, `Box` for `record Box[T]`.
    static CURRENT_GENERIC_RECORDS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// `(trait, method)` pairs left out of the trait's `dyn` signature: their
    /// types name the trait's associated types, which only an impl knows.
    static DYN_UNCALLABLE: RefCell<HashSet<(String, String)>> = RefCell::new(HashSet::new());
    /// Mangled names of non-`pub` items of brought modules, published from the
    /// merged AST at the start of lowering. It has to be set here rather than
    /// where the mangling happens, because compilation runs on a spawned thread
    /// and the two are not the same thread. See #13.
    static CURRENT_PRIVATE_ITEMS: RefCell<std::collections::HashSet<String>> =
        RefCell::new(std::collections::HashSet::new());
    /// Per-function shared-borrow (`&T`, non-slice) parameter mask.
    static CURRENT_SHARED_REF_PARAMS: RefCell<HashMap<String, Vec<bool>>> =
        RefCell::new(HashMap::new());
    /// For each function some constant's initialiser can reach, the constants
    /// its prologue may lower; functions absent here may lower any. See #145.
    static CONST_INIT_REACH: RefCell<HashMap<String, HashSet<String>>> =
        RefCell::new(HashMap::new());
    /// The order prologues lower the constants in: each after the constants
    /// its initialiser names (`const_prologue_order`).
    static CONST_ORDER: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static CURRENT_BRING_PREFIXES: RefCell<Vec<Vec<String>>> = const { RefCell::new(Vec::new()) };
    /// The number of the next lowering's first closure (`number_closures_from`).
    static FIRST_CLOSURE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Each brought module's own bring prefixes (`AstModule::module_brings`).
    static CURRENT_MODULE_BRINGS: RefCell<HashMap<String, Vec<String>>> = RefCell::new(HashMap::new());
    /// The function each lifted function (a closure, handler, `spawn` or
    /// `par for` body) was written in, so that its code counts as that
    /// function's module (#199).
    static LAMBDA_OWNERS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    /// The brought files, by the names their items' full names begin with. The
    /// other modules of `CURRENT_MODULE_BRINGS` are `mod` blocks.
    static CURRENT_FILES: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    /// The file or block that has a method, where its full name begins with
    /// another one's: `container__Sized__list__size` may be the program's.
    static METHOD_FILES: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    /// Names of the methods some impl declares with `self: &mut T`: a call
    /// `x.m()` to one lends `x` mutably, as `&mut x` would (#194).
    static CURRENT_MUT_SELF_METHODS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static CURRENT_BRING_MAPPINGS: RefCell<Vec<HashMap<String, String>>> = const { RefCell::new(Vec::new()) };
}

/// What `&mut e` lends when `e` is not a whole variable (#193).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lendable {
    /// A part of a local: lent in a cell and copied back after the call.
    Place,
    /// A part of a local reached through an index with effects.
    EffectfulIndex,
    /// A temporary: lent in a cell of its own, with nothing to copy back.
    No,
}

/// An index that can be evaluated twice: literals, names and arithmetic,
/// field reads and casts of those.
fn thir_effect_free(e: &crate::thir::ThirExpr) -> bool {
    use crate::thir::ThirExprKind as K;
    match &e.kind {
        K::Literal(_) | K::Value { .. } => true,
        K::BinOp { lhs, rhs, .. } => thir_effect_free(lhs) && thir_effect_free(rhs),
        K::UnaryOp { expr, .. } | K::Cast { expr, .. } => thir_effect_free(expr),
        K::Field { base, .. } | K::TupleIndex { base, .. } => thir_effect_free(base),
        K::Deref(inner) => thir_effect_free(inner),
        K::Index { base, indices } => {
            thir_effect_free(base) && indices.iter().all(thir_effect_free)
        }
        _ => false,
    }
}

/// Whether a variable of this type refers to another one, which it can change.
fn is_reference(ty: &IrType) -> bool {
    matches!(ty, IrType::MutRef(_) | IrType::Slice { is_mut: true, .. })
}

/// AST counterpart of `thir_effect_free`.
fn ast_effect_free(e: &AstExpr) -> bool {
    match e {
        AstExpr::IntLit { .. }
        | AstExpr::FloatLit { .. }
        | AstExpr::BoolLit { .. }
        | AstExpr::StringLit { .. }
        | AstExpr::Ident(_) => true,
        AstExpr::BinOp { lhs, rhs, .. } => ast_effect_free(lhs) && ast_effect_free(rhs),
        AstExpr::UnaryOp { expr, .. } | AstExpr::Cast { expr, .. } => ast_effect_free(expr),
        AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
            ast_effect_free(base)
        }
        AstExpr::Deref { expr, .. } => ast_effect_free(expr),
        AstExpr::Index { base, indices, .. } => {
            ast_effect_free(base) && indices.iter().all(ast_effect_free)
        }
        _ => false,
    }
}

/// Whether some impl declares a method `method` taking `self: &mut T` (#194).
pub(super) fn is_mut_self_method(method: &str) -> bool {
    CURRENT_MUT_SELF_METHODS.with(|m| m.borrow().contains(method))
}

/// Names a function body or initialiser refers to: callees, and functions
/// passed as values. Over-approximating is harmless: it only keeps a constant
/// out of a function that could not use it without a cycle.
fn referenced_names(visit_root: impl FnOnce(&mut dyn FnMut(&AstExpr))) -> HashSet<String> {
    let mut names = HashSet::new();
    visit_root(&mut |e: &AstExpr| match e {
        AstExpr::Call { callee, .. } => {
            names.insert(callee.name.clone());
        }
        AstExpr::Ident(id) => {
            names.insert(id.name.clone());
        }
        _ => {}
    });
    names
}

/// Decide which constants each function's prologue may lower (#145).
///
/// A prologue lowers the initialisers of the constants its function needs
/// (`constants`). A function that an initialiser can reach -- through calls, or
/// through other constants -- must not lower one that leads back to it, or
/// evaluating the constant never ends. Such a function gets only the constants
/// it can reach, minus any that reach the function itself: those form a
/// genuine cycle. Functions no initialiser reaches may lower any constant.
fn set_const_init_reach(ast: &crate::parser::ast::AstModule) -> Result<(), LowerError> {
    let mut edges: HashMap<String, HashSet<String>> = HashMap::new();
    let mut fns: HashSet<String> = HashSet::new();
    for f in &ast.functions {
        let names = referenced_names(|visit| {
            crate::pass::lint::walk_block_exprs(&f.body, &mut |e| visit(e))
        });
        fns.insert(f.name.name.clone());
        edges.insert(f.name.name.clone(), names);
    }
    let consts: HashSet<String> = ast.consts.iter().map(|c| c.name.name.clone()).collect();
    for c in &ast.consts {
        let names = referenced_names(|visit| {
            crate::pass::lint::walk_expr_tree(&c.value, &mut |e| visit(e))
        });
        edges.insert(c.name.name.clone(), names);
    }
    let reach = |start: &str| -> HashSet<String> {
        let mut seen = HashSet::new();
        let mut work: Vec<&str> = edges
            .get(start)
            .map(|n| n.iter().map(String::as_str).collect())
            .unwrap_or_default();
        while let Some(name) = work.pop() {
            if !(fns.contains(name) || consts.contains(name)) || !seen.insert(name.to_owned()) {
                continue;
            }
            if let Some(next) = edges.get(name) {
                work.extend(next.iter().map(String::as_str));
            }
        }
        seen
    };
    let const_reach: HashMap<&str, HashSet<String>> =
        consts.iter().map(|c| (c.as_str(), reach(c))).collect();
    let mut limits: HashMap<String, HashSet<String>> = HashMap::new();
    for f in &fns {
        if !const_reach.values().any(|r| r.contains(f)) {
            continue;
        }
        // A body that names a constant leading back to it is circular: the
        // constant's value would need the function to have run already.
        let named = &edges[f.as_str()];
        if let Some(c) = ast
            .consts
            .iter()
            .find(|c| named.contains(&c.name.name) && const_reach[c.name.name.as_str()].contains(f))
        {
            return Err(LowerError::Unsupported {
                detail: format!(
                    "constant `{}` is circular: its initialiser calls `{f}`, which uses `{}`",
                    c.name.name, c.name.name
                ),
                span: c.span,
            });
        }
        // The constants this body names, and those they depend on, unless one
        // leads back here.
        let allowed: HashSet<String> = reach(f)
            .into_iter()
            .filter(|n| consts.contains(n) && !const_reach[n.as_str()].contains(f))
            .collect();
        limits.insert(f.clone(), allowed);
    }
    CONST_INIT_REACH.with(|r| *r.borrow_mut() = limits);

    // The order prologues lower constants in: each after the constants its
    // initialiser names. It was name order, so `const A: i64 = B + 1` could
    // not see `B` -- declared before or after it -- and failed with "cannot
    // find `B`". Depth-first in name order, so where name order already
    // worked it is unchanged, and the IR with it. Only names that refer to a
    // constant count: a local in the initialiser that shares a constant's
    // name (`const A: i64 = { val A = 3; A + 1 }`) is not a use of it, and
    // counting it made a circle out of a program that compiled.
    let const_deps: HashMap<String, HashSet<String>> = ast
        .consts
        .iter()
        .map(|c| {
            (
                c.name.name.clone(),
                crate::compiler::free_symbol_uses(&c.value, &consts),
            )
        })
        .collect();
    fn visit<'a>(
        name: &'a str,
        edges: &'a HashMap<String, HashSet<String>>,
        consts: &HashSet<String>,
        done: &mut HashSet<&'a str>,
        path: &mut Vec<&'a str>,
        order: &mut Vec<String>,
    ) -> Result<(), Vec<String>> {
        if done.contains(name) {
            return Ok(());
        }
        if let Some(at) = path.iter().position(|p| *p == name) {
            let mut cycle: Vec<String> = path[at..].iter().map(|s| (*s).to_owned()).collect();
            cycle.push(name.to_owned());
            return Err(cycle);
        }
        path.push(name);
        let mut deps: Vec<&String> = edges
            .get(name)
            .map(|n| n.iter().filter(|d| consts.contains(*d)).collect())
            .unwrap_or_default();
        deps.sort();
        for dep in deps {
            visit(dep, edges, consts, done, path, order)?;
        }
        path.pop();
        done.insert(name);
        order.push(name.to_owned());
        Ok(())
    }
    let mut names: Vec<&String> = consts.iter().collect();
    names.sort();
    let mut order = Vec::with_capacity(names.len());
    let mut done = HashSet::new();
    for name in names {
        if let Err(cycle) = visit(
            name,
            &const_deps,
            &consts,
            &mut done,
            &mut Vec::new(),
            &mut order,
        ) {
            let first = &cycle[0];
            let span = ast
                .consts
                .iter()
                .find(|c| &c.name.name == first)
                .map_or(Span::at(0), |c| c.span);
            // `A` uses `B`, which uses `A`.
            let chain = format!(
                "`{first}` uses {}",
                cycle[1..]
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(", which uses ")
            );
            return Err(LowerError::Unsupported {
                detail: format!("constant `{first}` is circular: {chain}"),
                span,
            });
        }
    }
    CONST_ORDER.with(|o| *o.borrow_mut() = order);
    Ok(())
}

/// The value of `const X: T = value` as code that makes a `T`:
/// `{ val X: T = value; X }`. The declared type was read by nothing, so
/// `const A: str = 3` compiled and an `f32` constant was an `f64`.
fn typed_constant(c: &crate::parser::ast::AstConst) -> AstExpr {
    use crate::parser::ast::{AstScalarKind as K, AstType};
    let Some(ty) = &c.ty else {
        return c.value.clone();
    };
    // A literal of the type it has anyway needs nothing.
    let same = match (&c.value, ty) {
        (AstExpr::IntLit { .. }, AstType::Scalar(K::I64, _))
        | (AstExpr::FloatLit { .. }, AstType::Scalar(K::F64, _))
        | (AstExpr::BoolLit { .. }, AstType::Scalar(K::Bool, _)) => true,
        (AstExpr::StringLit { .. }, AstType::Named(name, _)) => name == "str",
        _ => false,
    };
    if same {
        return c.value.clone();
    }
    AstExpr::Block(AstBlock {
        scope_id: 0,
        stmts: vec![AstStmt::Let {
            name: c.name.clone(),
            ty: Some(ty.clone()),
            init: Box::new(c.value.clone()),
            is_var: false,
            span: c.span,
        }],
        tail: Some(Box::new(AstExpr::Ident(c.name.clone()))),
        span: c.span,
    })
}

/// The order a prologue lowers `defs`, the global constants, in: each after
/// the constants its initialiser names (`set_const_init_reach`). Any the
/// order does not know follow in name order.
pub(crate) fn const_prologue_order(defs: &HashMap<String, AstExpr>) -> Vec<String> {
    let mut order: Vec<String> = CONST_ORDER.with(|o| {
        o.borrow()
            .iter()
            .filter(|n| defs.contains_key(*n))
            .cloned()
            .collect()
    });
    let known: HashSet<String> = order.iter().cloned().collect();
    let mut rest: Vec<String> = defs
        .keys()
        .filter(|n| !known.contains(*n))
        .cloned()
        .collect();
    rest.sort();
    order.extend(rest);
    order
}

/// Whether function `fn_name`'s prologue may lower constant `const_name`.
/// A monomorphised copy (`nine__`, `id__i64`) follows its source function.
pub(crate) fn const_in_prologue(const_name: &str, fn_name: &str) -> bool {
    CONST_INIT_REACH.with(|r| {
        let limits = r.borrow();
        let allowed = limits.get(fn_name).or_else(|| {
            fn_name
                .split_once("__")
                .and_then(|(base, _)| limits.get(base))
        });
        allowed.is_none_or(|a| a.contains(const_name))
    })
}

/// The prefixes a file's `bring`s make items reachable by: a brought
/// file's stem, and a stdlib module's mangled name and its last segment.
pub(crate) fn bring_prefixes(brings: &[crate::parser::ast::AstBring]) -> Vec<String> {
    let mut prefixes: Vec<String> = Vec::new();
    let mut add = |p: String| {
        if !prefixes.contains(&p) {
            prefixes.push(p);
        }
    };
    for bring in brings {
        match &bring.path {
            crate::parser::ast::BringPath::File(rel_path) => {
                add(file_bring_stem(rel_path));
            }
            crate::parser::ast::BringPath::Stdlib(name) => {
                add(name.replace(['.', '-'], "_"));
                add(stdlib_bring_qualifier(name).to_string());
            }
        }
    }
    prefixes
}

fn file_bring_stem(rel_path: &str) -> String {
    std::path::Path::new(rel_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("module")
        .replace(['.', '-'], "_")
}

fn stdlib_bring_qualifier(name: &str) -> &str {
    match name.rfind('.') {
        Some(last_dot) => &name[last_dot + 1..],
        None => name,
    }
}

/// The files `brings` names, by what code calls them: `string` for
/// `std.string`.
pub(crate) fn bring_qualifiers(brings: &[crate::parser::ast::AstBring]) -> HashMap<String, String> {
    let mut mappings = HashMap::new();
    for bring in brings {
        match &bring.path {
            crate::parser::ast::BringPath::File(rel_path) => {
                let stem = file_bring_stem(rel_path);
                mappings.insert(stem.clone(), stem);
            }
            crate::parser::ast::BringPath::Stdlib(name) => {
                mappings.insert(
                    stdlib_bring_qualifier(name).to_string(),
                    name.replace(['.', '-'], "_"),
                );
            }
        }
    }
    mappings
}

fn set_current_brings(brings: &[crate::parser::ast::AstBring]) {
    CURRENT_BRING_PREFIXES.with(|p| {
        p.borrow_mut().push(bring_prefixes(brings));
    });
    CURRENT_BRING_MAPPINGS.with(|m| {
        m.borrow_mut().push(bring_qualifiers(brings));
    });
}

/// The brought module whose file declares `name` (`async` for
/// `async__try_recv`, `radio` for a function of a brought `radio.iris`), or
/// `None` for a name of the program's own file. Impl methods are mangled
/// `Type__method` too, so only a brought module's prefix counts.
pub(crate) fn declaring_module(name: &str) -> Option<String> {
    CURRENT_BRING_PREFIXES.with(|p| {
        p.borrow().last().and_then(|prefixes| {
            prefixes
                .iter()
                .filter(|pre| {
                    name.strip_prefix(pre.as_str())
                        .is_some_and(|rest| rest.len() > 2 && rest.starts_with("__"))
                })
                .max_by_key(|pre| pre.len())
                .cloned()
        })
    })
}

/// Record that the lifted function `lambda` (a closure, handler, `spawn` or
/// `par for` body) was written in the function `owner`, itself perhaps
/// lifted.
pub(crate) fn note_lambda_owner(lambda: &str, owner: &str) {
    LAMBDA_OWNERS.with(|o| {
        o.borrow_mut().insert(lambda.to_string(), owner.to_string());
    });
}

/// Notes that the method with the full name `full` is written in `file`.
pub(crate) fn note_method_file(full: &str, file: &str) {
    if module_of_fn(full).unwrap_or_default() != file {
        METHOD_FILES.with(|m| m.borrow_mut().insert(full.to_owned(), file.to_owned()));
    }
}

/// The file noted for the method `full`, or for the one it is an instance of.
fn method_file(full: &str) -> Option<String> {
    METHOD_FILES.with(|m| {
        let noted = m.borrow();
        if let Some(file) = noted.get(full) {
            return Some(file.clone());
        }
        let instance_of = |method: &str| {
            let rest = full.strip_prefix(method);
            rest.is_some_and(|rest| rest.starts_with("__"))
        };
        noted
            .iter()
            .filter(|(method, _)| instance_of(method))
            .max_by_key(|(method, _)| method.len())
            .map(|(_, file)| file.clone())
    })
}

/// The functions that `x.method()` can mean in the code of `from_fn`, where
/// no type has such a method: those of its own file, and of the `mod` block it
/// is in. `twice` was looked for in the program alone, so a file that calls
/// `4.twice()` for its own `twice` could be run, but not brought.
pub(crate) fn extensions_in_sight(from_fn: &str, method: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut here = module_of_fn(from_fn);
    while let Some(file) = here {
        names.push(format!("{file}__{method}"));
        if CURRENT_FILES.with(|f| f.borrow().contains(&file)) {
            return names;
        }
        here = file.rsplit_once("__").map(|(outer, _)| outer.to_owned());
    }
    // In a block, the name of a built-in means that (#199).
    if names.is_empty() || !typeck::is_builtin_call_name(method) {
        names.push(method.to_owned());
    }
    names
}

thread_local! {
    /// The function being checked or lowered is a brought module's. A bare
    /// name there is something that module brings, not the program's.
    static IN_MODULE_CODE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Names are read as the code of one function until this is dropped.
pub(crate) struct CodeOf(bool);

/// Types named until the result is dropped are named in the code of the
/// function `fn_name`.
pub(crate) fn code_of(fn_name: &str) -> CodeOf {
    let of_module = module_of_fn(fn_name).is_some();
    CodeOf(IN_MODULE_CODE.with(|m| m.replace(of_module)))
}

impl Drop for CodeOf {
    fn drop(&mut self) {
        IN_MODULE_CODE.with(|m| m.set(self.0));
    }
}

/// Whether code in the function `from_fn` means the program's own definition
/// by `name`, although a brought module exports the name too. It did not:
/// `def area(..)` beside `bring "shapes.iris"` was never called, and the
/// module's `area` was (known-issues #214).
pub(crate) fn names_own_item(
    from_fn: &str,
    name: &str,
    module: &IrModule,
    generic_fns: &HashMap<String, crate::parser::ast::AstFunction>,
    const_defs: &HashMap<String, AstExpr>,
) -> bool {
    module_of_fn(from_fn).is_none()
        && (CURRENT_FN_ASTS.with(|m| m.borrow().contains_key(name))
            || generic_fns.contains_key(name)
            || const_defs.contains_key(name)
            || module.struct_def(name).is_some()
            || module.enum_def(name).is_some()
            || module.type_alias(name).is_some())
}

/// The brought module whose code the function `fn_name` is (`json` for
/// `json__json_parse_flat`), or `None` for the program's own file. Unlike
/// `declaring_module`, this also knows modules that only other modules
/// bring. A lifted closure, handler, `spawn` or `par for` body belongs to
/// the module of the function it was written in.
pub(crate) fn module_of_fn(fn_name: &str) -> Option<String> {
    let mut fn_name = fn_name.to_string();
    // Closures nest; each owner was lifted before the closures inside it,
    // so the chain ends. The bound guards against a cycle all the same.
    for _ in 0..64 {
        match LAMBDA_OWNERS.with(|o| o.borrow().get(&fn_name).cloned()) {
            Some(owner) => fn_name = owner,
            None => break,
        }
    }
    let fn_name = fn_name.as_str();
    if let Some(file) = method_file(fn_name) {
        return (!file.is_empty()).then_some(file);
    }
    CURRENT_MODULE_BRINGS.with(|m| {
        m.borrow()
            .keys()
            .filter(|k| {
                fn_name
                    .strip_prefix(k.as_str())
                    .is_some_and(|rest| rest.len() > 2 && rest.starts_with("__"))
            })
            .max_by_key(|k| k.len())
            .cloned()
    })
}

/// `func` with its body as that of a closure that it makes, whose return type
/// lowering finds out.
fn returning_its_body(func: &crate::parser::ast::AstFunction) -> crate::parser::ast::AstFunction {
    use crate::parser::ast::{AstBlock, AstExpr, AstStmt, AstType};
    // No other expression is there, so nothing is known about this one.
    let nowhere = Span::at(u32::MAX);
    let closure = AstExpr::Lambda {
        params: Vec::new(),
        body: Box::new(AstExpr::Block(func.body.clone())),
        span: nowhere,
    };
    let name = Ident {
        name: "__body".to_owned(),
        span: nowhere,
    };
    let made = AstStmt::Let {
        name,
        ty: None,
        init: Box::new(closure),
        is_var: false,
        span: nowhere,
    };
    crate::parser::ast::AstFunction {
        // Under its own name it would be lowered from the checked tree.
        name: Ident {
            name: format!("{}__body", func.name.name),
            span: func.name.span,
        },
        return_ty: AstType::Named("unit".to_owned(), nowhere),
        body: AstBlock {
            scope_id: 0,
            stmts: vec![made],
            tail: None,
            span: nowhere,
        },
        ..func.clone()
    }
}

/// Number the closures of this thread's next lowering from `first`, so that
/// their names differ from those of programs compiled before. The REPL keeps
/// function values from one input to the next.
pub(crate) fn number_closures_from(first: u32) {
    FIRST_CLOSURE.set(first);
}

fn is_generic_record(full: &str) -> bool {
    CURRENT_GENERIC_RECORDS.with(|r| r.borrow().contains(full))
}

/// The function or method with the full name `full`, if it is not generic.
fn declaration_of(full: &str) -> Option<crate::parser::ast::AstFunction> {
    CURRENT_FN_ASTS
        .with(|m| m.borrow().get(full).cloned())
        .or_else(|| CURRENT_METHOD_ASTS.with(|m| m.borrow().get(full).cloned()))
}

/// Of the items whose full name ends in the name asked for, the one it
/// means: the longest, then the first in order. A method is meant only where
/// nothing else has the name and one type alone has such a method; `area`
/// was the `area` of whichever type sorted first.
fn the_item_meant(mut candidates: Vec<String>) -> Option<String> {
    candidates.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    candidates.dedup();
    let is_method = |c: &String| CURRENT_METHOD_ASTS.with(|m| m.borrow().contains_key(c));
    let (methods, items): (Vec<String>, Vec<String>) = candidates.into_iter().partition(is_method);
    match (items.into_iter().next(), methods.as_slice()) {
        (Some(item), _) => Some(item),
        (None, [method]) => Some(method.clone()),
        _ => None,
    }
}

/// Whether `candidate`, an item the bare name `name` could resolve to, is
/// out of sight of code in the function `from_fn` (#199).
///
/// Only builtin names are judged. Inside a brought module, a builtin's name
/// means the builtin unless the module itself, or a module it brings,
/// defines it; the program's own file is never brought, so its items are
/// never in sight. Before this, every module saw every item: a program that
/// defined `split` broke std.json, whose `split(text, ",")` called it.
pub(crate) fn builtin_name_hidden(from_fn: &str, name: &str, candidate: &str) -> bool {
    if !typeck::is_builtin_call_name(name) {
        return false;
    }
    let Some(here) = module_of_fn(from_fn) else {
        return false;
    };
    if candidate == name {
        return true;
    }
    let Some(owner) = candidate
        .strip_suffix(name)
        .and_then(|rest| rest.strip_suffix("__"))
    else {
        return false;
    };
    if owner == here {
        return false;
    }
    CURRENT_MODULE_BRINGS.with(|m| {
        m.borrow()
            .get(&here)
            .is_some_and(|brings| !brings.iter().any(|b| b == owner))
    })
}

/// The files, by what their items' full names begin with, that code in the
/// function `from_fn` can mean one of by the bare name `name`, the first one
/// first. For a builtin's name in a brought module these are the module and
/// those in its sight; the longest name was taken, not the nearest module's.
pub(crate) fn files_to_search(from_fn: &str, name: &str) -> Vec<String> {
    let module = typeck::is_builtin_call_name(name).then(|| module_of_fn(from_fn));
    if let Some(here) = module.flatten() {
        let brings = CURRENT_MODULE_BRINGS.with(|m| m.borrow().get(&here).cloned());
        return std::iter::once(here)
            .chain(brings.into_iter().flatten())
            .collect();
    }
    CURRENT_BRING_PREFIXES.with(|p| p.borrow().last().cloned().unwrap_or_default())
}

fn clear_current_brings() {
    CURRENT_BRING_PREFIXES.with(|p| {
        p.borrow_mut().pop();
    });
    CURRENT_BRING_MAPPINGS.with(|m| {
        m.borrow_mut().pop();
    });
}

fn resolve_qualifier(qualifier: &str) -> String {
    CURRENT_BRING_MAPPINGS.with(|m| {
        m.borrow()
            .last()
            .and_then(|map| map.get(qualifier))
            .cloned()
            .unwrap_or_else(|| qualifier.to_string())
    })
}

/// Whether `file.field` is the constant with the full name `constant`.
fn names_constant(file: &str, field: &str, constant: &str) -> bool {
    constant
        .rsplit_once("__")
        .is_some_and(|(home, own)| own == field && resolve_qualifier(file) == home)
}

/// Whether `body` reads the constant `name` as `file.NAME`.
fn reads_qualified_constant(body: &AstExpr, name: &str) -> bool {
    let mut found = false;
    crate::pass::lint::walk_expr_tree(body, &mut |e| {
        if let AstExpr::FieldAccess { base, field, .. } = e {
            found |= matches!(base.as_ref(), AstExpr::Ident(file)
                if names_constant(&file.name, field, name));
        }
    });
    found
}

/// Whether `name` is a brought module qualifier (`string`, `collections`,
/// ...) rather than a value. HIR resolution records these so a qualified
/// call's base is not an unresolved name.
pub(crate) fn is_bring_qualifier(name: &str) -> bool {
    CURRENT_BRING_MAPPINGS.with(|m| m.borrow().last().is_some_and(|map| map.contains_key(name)))
        || CURRENT_BRING_PREFIXES.with(|p| {
            p.borrow()
                .last()
                .is_some_and(|prefixes| prefixes.iter().any(|prefix| prefix == name))
        })
}

/// Prefer a local declaration, then direct imports, then a unique transitive
/// match. Import order must never decide the vtable of a bare `dyn Trait`.
fn resolve_trait_name(
    name: &str,
    traits: &std::collections::HashMap<String, Vec<TraitMethodSig>>,
    span: Span,
) -> Result<String, LowerError> {
    if traits.contains_key(name) {
        return Ok(name.to_owned());
    }
    if let Some((qualifier, item)) = name.split_once('.') {
        let full = format!("{}__{item}", resolve_qualifier(qualifier));
        if traits.contains_key(&full) {
            return Ok(full);
        }
        return Err(LowerError::rich(
            "E0108",
            crate::diagnostics::Diagnostic::error(format!("cannot find trait `{name}`"))
                .with_primary_span(span.start.0, span.end.0, None),
        ));
    }
    let mut candidates: Vec<String> = CURRENT_BRING_PREFIXES.with(|prefixes| {
        prefixes
            .borrow()
            .last()
            .into_iter()
            .flatten()
            .map(|prefix| format!("{prefix}__{name}"))
            .filter(|key| traits.contains_key(key))
            .collect()
    });
    if candidates.is_empty() {
        let suffix = format!("__{name}");
        candidates.extend(traits.keys().filter(|key| key.ends_with(&suffix)).cloned());
    }
    CURRENT_PRIVATE_ITEMS.with(|p| candidates.retain(|key| !p.borrow().contains(key)));
    candidates.sort();
    match candidates.as_slice() {
        [] => Ok(name.to_owned()),
        [only] => Ok(only.clone()),
        _ => {
            let choices = candidates
                .iter()
                .map(|key| format!("`dyn {}`", key.replace("__", ".")))
                .collect::<Vec<_>>()
                .join(" or ");
            Err(LowerError::rich(
                "E0108",
                crate::diagnostics::Diagnostic::error(format!("trait `{name}` is ambiguous"))
                    .with_primary_span(span.start.0, span.end.0, None)
                    .with_help(format!("qualify the trait as {choices}")),
            ))
        }
    }
}

pub(crate) fn resolve_brought_name(name: &str, module: &IrModule) -> String {
    // The program's own type wins over a brought one of the same name.
    let own = module.struct_def(name).is_some()
        || module.enum_def(name).is_some()
        || module.type_alias(name).is_some();
    if own && !IN_MODULE_CODE.with(std::cell::Cell::get) {
        return name.to_string();
    }
    let resolved = CURRENT_BRING_PREFIXES.with(|prefixes_stack| {
        if let Some(prefixes) = prefixes_stack.borrow().last() {
            for prefix in prefixes.iter() {
                let candidate = format!("{}__{}", prefix, name);
                if CURRENT_PRIVATE_ITEMS.with(|p| p.borrow().contains(&candidate)) {
                    continue;
                }
                if module.struct_def(&candidate).is_some()
                    || module.enum_def(&candidate).is_some()
                    || module.type_alias(&candidate).is_some()
                {
                    return Some(candidate);
                }
            }
        }
        None
    });
    if let Some(res) = resolved {
        return res;
    }
    if module.struct_def(name).is_some()
        || module.enum_def(name).is_some()
        || module.type_alias(name).is_some()
    {
        return name.to_string();
    }
    // Fallback: scan all type registries for any mangled candidate matching `*__name`.
    // Ignore mangled generic struct specializations (`Generic__Arg`) so an
    // uninstantiated template specialization like `SignalBox__T` never shadows `T`.
    let suffix = format!("__{}", name);
    let mut candidates: Vec<String> = Vec::new();
    for key in module.struct_defs.keys() {
        if let Some(prefix) = key.strip_suffix(&suffix) {
            if !module.generic_struct_names.contains(prefix) {
                candidates.push(key.clone());
            }
        }
    }
    for key in module.enum_defs.keys() {
        if key.ends_with(&suffix) {
            candidates.push(key.clone());
        }
    }
    for key in module.type_aliases.keys() {
        if key.ends_with(&suffix) {
            candidates.push(key.clone());
        }
    }
    CURRENT_PRIVATE_ITEMS.with(|p| {
        let priv_set = p.borrow();
        candidates.retain(|c| !priv_set.contains(c));
    });
    if !candidates.is_empty() {
        candidates.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        return candidates.remove(0);
    }
    name.to_string()
}

use crate::error::LowerError;
use crate::ir::block::BlockId;
use crate::ir::function::Param;
use crate::ir::instr::{BinOp, IrInstr, ScalarUnaryOp};
use crate::ir::module::{IrFunctionBuilder, IrModule};
use crate::ir::types::{DType, IrType, TraitMethodSig};
use crate::ir::value::ValueId;
use crate::parser::ast::{
    AstBinOp, AstBlock, AstExpr, AstModule, AstStmt, AstType, AstUnaryOp, Ident,
};
use crate::parser::lexer::Span;

/// The type an impl is for, by its name in `module`, and the part of its
/// methods' names that stands for it.
fn impl_names(
    imp: &crate::parser::ast::AstImplDef,
    module: &IrModule,
) -> Result<(String, String), LowerError> {
    let Some(target) = &imp.target_ty else {
        return Ok((imp.type_name.clone(), imp.type_name.clone()));
    };
    let ty = lower_type_with_structs(target, module)?;
    let key = format!("{}_{}", imp.type_name, mangle_ir_type(&ty));
    Ok(match ty {
        IrType::Struct { name, .. } | IrType::Enum { name, .. } => (name, key),
        _ => (imp.type_name.clone(), key),
    })
}

/// Lower an `AstModule` to an `IrModule`.
pub fn lower(ast: &AstModule, module_name: &str) -> Result<IrModule, LowerError> {
    typeck::clear_hints();
    set_current_brings(&ast.brings);
    CURRENT_PRIVATE_ITEMS.with(|p| {
        *p.borrow_mut() = ast.private_items.clone();
    });
    CURRENT_MODULE_BRINGS.with(|m| {
        *m.borrow_mut() = ast.module_brings.clone();
    });
    CURRENT_FILES.with(|f| *f.borrow_mut() = ast.name_uses.files.clone());
    struct ScopeGuard;
    impl Drop for ScopeGuard {
        fn drop(&mut self) {
            DYN_UNCALLABLE.with(|d| d.borrow_mut().clear());
            instances::clear();
            recursive::clear();
            static_asserts::clear();
            CURRENT_METHOD_ASTS.with(|m| m.borrow_mut().clear());
            CURRENT_TRAIT_METHODS.with(|m| m.borrow_mut().clear());
            CURRENT_GENERIC_RECORDS.with(|r| r.borrow_mut().clear());
            clear_current_brings();
            CURRENT_PRIVATE_ITEMS.with(|p| {
                p.borrow_mut().clear();
            });
            CURRENT_MODULE_BRINGS.with(|m| {
                m.borrow_mut().clear();
            });
            LAMBDA_OWNERS.with(|o| o.borrow_mut().clear());
            METHOD_FILES.with(|m| m.borrow_mut().clear());
            CURRENT_FILES.with(|f| f.borrow_mut().clear());
        }
    }
    let _guard = ScopeGuard;

    let mut module = IrModule::new(module_name);

    // Resolve dyn names in record fields and trait signatures against all
    // declarations, even before the method signatures have been lowered.
    for t in &ast.traits {
        module.add_trait_def(t.name.name.clone(), Vec::new());
    }

    // 0. Register type aliases so structs/functions can reference them.
    for alias in ast.type_aliases.iter().filter(|a| a.params.is_empty()) {
        let ir_ty = lower_type(&alias.ty)?;
        module
            .add_type_alias(alias.name.clone(), ir_ty)
            .map_err(|_| LowerError::DuplicateFunction {
                name: alias.name.clone(),
                span: alias.span,
            })?;
    }

    // 1. Register enum definitions so functions can reference them.
    //
    // A payload may name an enum -- its own (`choice Nat { Zero, Succ(Nat) }`)
    // or one declared later. `lower_type` knows no enums and made that an
    // empty record, so native code unboxed the payload as a record and
    // failed with "unbox_native_object type mismatch (tag=18)".
    let enum_variants: HashMap<String, Vec<String>> = ast
        .enums
        .iter()
        .map(|e| {
            (
                e.name.name.clone(),
                e.variants.iter().map(|v| v.name.name.clone()).collect(),
            )
        })
        .collect();
    for e in &ast.enums {
        let variants: Vec<String> = e.variants.iter().map(|v| v.name.name.clone()).collect();
        let variant_fields: Vec<Vec<IrType>> = e
            .variants
            .iter()
            .map(|v| {
                v.fields
                    .iter()
                    .map(|t| Ok(resolve_enum_refs(lower_type(t)?, &enum_variants)))
                    .collect::<Result<Vec<_>, LowerError>>()
            })
            .collect::<Result<_, _>>()?;
        module
            .add_enum_def(e.name.name.clone(), variants, variant_fields)
            .map_err(|_| LowerError::DuplicateFunction {
                name: e.name.name.clone(),
                span: e.name.span,
            })?;
    }

    // 2. Register struct definitions so functions can reference them.
    // Also, pre-collect and monomorphize generic struct applications on demand.
    let mut generic_apps = std::collections::HashSet::new();
    for s in &ast.structs {
        for f in &s.fields {
            collect_generic_apps_in_type(&f.ty, &mut generic_apps);
        }
    }
    let payloads = ast.enums.iter().flat_map(|e| &e.variants);
    let state = ast.state_vars.iter().map(|v| &v.ty);
    for ty in payloads.flat_map(|v| &v.fields).chain(state) {
        collect_generic_apps_in_type(ty, &mut generic_apps);
    }
    for f in &ast.functions {
        for p in &f.params {
            collect_generic_apps_in_type(&p.ty, &mut generic_apps);
        }
        collect_generic_apps_in_type(&f.return_ty, &mut generic_apps);
        collect_generic_apps_in_block(&f.body, &mut generic_apps);
    }
    for i in &ast.impls {
        for m in &i.methods {
            for p in &m.params {
                collect_generic_apps_in_type(&p.ty, &mut generic_apps);
            }
            collect_generic_apps_in_type(&m.return_ty, &mut generic_apps);
            collect_generic_apps_in_block(&m.body, &mut generic_apps);
        }
    }

    handlers::check_continuations(ast)?;
    set_const_init_reach(ast)?;
    constants::start(ast);
    let const_defs_map: HashMap<String, AstExpr> = ast
        .consts
        .iter()
        .map(|c| (c.name.name.clone(), c.value.clone()))
        .collect();
    let mut const_ints_tmp: HashMap<String, usize> = HashMap::new();
    for _ in 0..=ast.consts.len() {
        let mut progressed = false;
        for c in &ast.consts {
            if !const_ints_tmp.contains_key(&c.name.name) {
                if let Some(val) = eval_const_usize_expr(&c.value, &const_ints_tmp) {
                    const_ints_tmp.insert(c.name.name.clone(), val);
                    if let Ok(iv) = i64::try_from(val) {
                        module.const_ints.insert(c.name.name.clone(), iv);
                    }
                    progressed = true;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    let mut generic_struct_templates = std::collections::HashMap::new();
    for s in &ast.structs {
        if !s.type_params.is_empty() {
            generic_struct_templates.insert(s.name.name.clone(), s.clone());
            module.generic_struct_names.insert(s.name.name.clone());
            CURRENT_GENERIC_RECORDS.with(|r| r.borrow_mut().insert(s.name.name.clone()));
            module
                .generic_struct_asts
                .insert(s.name.name.clone(), s.clone());
        }
    }

    // Pre-register all struct names so forward references and brought module
    // record field references can be resolved by resolve_brought_name.
    for s in &ast.structs {
        let _ = module.add_struct_def(s.name.name.clone(), Vec::new());
    }

    // Choice payloads were lowered in step 1, before any record was
    // registered, with names as written. A payload naming a type from a
    // brought module (`K`, registered as `a__K`) is resolved here the way
    // record fields are, or the checker rejects `R.S(K.A)` with "this
    // argument is `K`, but the parameter is `K`" (known issue #184).
    let enum_names: Vec<String> = module.enum_defs.keys().cloned().collect();
    for name in enum_names {
        let fields = module
            .enum_variant_fields(&name)
            .cloned()
            .unwrap_or_default();
        let resolved: Vec<Vec<IrType>> = fields
            .into_iter()
            .map(|v| {
                v.into_iter()
                    .map(|t| types::resolve_brought_refs(t, &module))
                    .collect()
            })
            .collect();
        if let Some(entry) = module.enum_defs.get_mut(&name) {
            entry.1 = resolved;
        }
    }

    // Register non-generic struct definitions.
    for s in &ast.structs {
        if s.type_params.is_empty() {
            let fields: Vec<(String, IrType)> = s
                .fields
                .iter()
                .map(|f| {
                    Ok((
                        f.name.name.clone(),
                        lower_type_with_structs(&f.ty, &module)?,
                    ))
                })
                .collect::<Result<_, LowerError>>()?;
            let defaults: Vec<Option<AstExpr>> =
                s.fields.iter().map(|f| f.default.clone()).collect();
            if s.is_copy {
                module.copy_structs.insert(s.name.name.clone());
            }
            module.struct_defs.insert(s.name.name.clone(), fields);
            if defaults.iter().any(|d| d.is_some()) {
                module.struct_defaults.insert(s.name.name.clone(), defaults);
            }
        }
    }

    // Register generic struct templates so field access works inside generic
    // functions.  We use `lower_type_with_structs` (without Infer substitution)
    // so type params appear as `Struct { name: "T", fields: [] }` — a marker
    // that can be substituted with the concrete type at monomorphization time.
    // Sorted, because `generic_struct_templates` is a `HashMap` and the order
    // in which templates are registered decides the order their monomorphised
    // instantiations are created. With a nested generic that changed the
    // resulting IR between runs of the same program. See known-issues #21.
    let mut template_names: Vec<&String> = generic_struct_templates.keys().collect();
    template_names.sort();
    for name in template_names {
        let template = &generic_struct_templates[name];
        let fields: Vec<(String, IrType)> = template
            .fields
            .iter()
            .map(|f| {
                Ok((
                    f.name.name.clone(),
                    lower_type_with_structs(&f.ty, &module)?,
                ))
            })
            .collect::<Result<_, LowerError>>()?;
        let defaults: Vec<Option<AstExpr>> =
            template.fields.iter().map(|f| f.default.clone()).collect();
        // The first registration pass deliberately inserted an empty
        // placeholder for every struct name. Populate that placeholder here;
        // `add_struct_def` would reject it as a duplicate and silently leave
        // generic templates with zero fields, breaking every later `.field`
        // access on a monomorphized record.
        module.struct_defs.insert(name.clone(), fields);
        if defaults.iter().any(|d| d.is_some()) {
            module.struct_defaults.insert(name.clone(), defaults);
        }
    }

    // The third part counts the instances of the same record this one is in.
    let mut worklist: Vec<(String, Vec<AstType>, usize)> =
        (generic_apps.into_iter().map(|(n, args)| (n, args, 0))).collect();
    let mut processed_apps = std::collections::HashSet::new();

    while let Some((base_name, type_args, within)) = worklist.pop() {
        // `Pair<i64>`, written in the program, of a brought file's record.
        let base_name = resolve_brought_name(&base_name, &module);
        if !processed_apps.insert((base_name.clone(), type_args.clone())) {
            continue;
        }
        if let Some(template) = generic_struct_templates.get(&base_name).cloned() {
            if within > recursive::DEEPEST_INSTANCE {
                return Err(recursive::endless(&template));
            }
            let mut type_subs = std::collections::HashMap::new();
            let mut constructor_subs = std::collections::HashMap::new();
            let mut const_subs = std::collections::HashMap::new();
            for (p, arg) in template.type_params.iter().zip(type_args.iter()) {
                match p {
                    crate::parser::ast::AstGenericParam::Type(p_name, _, _) => {
                        type_subs.insert(p_name.clone(), arg.clone());
                    }
                    crate::parser::ast::AstGenericParam::Hkt(p_name, _, _, _) => {
                        let target_constructor = match arg {
                            AstType::Named(n, _) => n.clone(),
                            AstType::Generic { name: n, .. } => n.clone(),
                            _ => "".to_string(),
                        };
                        constructor_subs.insert(p_name.clone(), target_constructor);
                    }
                    crate::parser::ast::AstGenericParam::Const { name: p_name, .. } => {
                        if let Some(val) = const_arg_usize(arg, &const_defs_map) {
                            const_subs.insert(p_name.clone(), val);
                        }
                    }
                }
            }

            let mut substituted_fields = Vec::new();
            let mut local_apps = std::collections::HashSet::new();
            for f in &template.fields {
                let sub_ty = substitute_ast_type_with_consts(
                    &f.ty,
                    &type_subs,
                    &constructor_subs,
                    &const_subs,
                );
                collect_generic_apps_in_type(&sub_ty, &mut local_apps);
                substituted_fields.push((f.name.name.clone(), sub_ty));
            }

            for app in local_apps {
                if !processed_apps.contains(&app) {
                    let within = within + usize::from(app.0 == base_name);
                    worklist.push((app.0, app.1, within));
                }
            }

            // Lower the fields of the monomorphized struct.
            let mut lowered_fields = Vec::new();
            for (f_name, f_ty) in substituted_fields {
                lowered_fields.push((f_name, lower_type_with_structs(&f_ty, &module)?));
            }

            // Register the monomorphized struct definition.
            let mangled_name = format!(
                "{}__{}",
                base_name,
                template
                    .type_params
                    .iter()
                    .zip(type_args.iter())
                    .map(|(p, arg)| match p {
                        crate::parser::ast::AstGenericParam::Const { .. } => {
                            if let Some(val) = const_arg_usize(arg, &const_defs_map) {
                                Ok(val.to_string())
                            } else {
                                lower_type_with_structs(arg, &module).map(|t| mangle_ir_type(&t))
                            }
                        }
                        _ => lower_type_with_structs(arg, &module).map(|t| mangle_ir_type(&t)),
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .join("_")
            );
            let is_copy_ok = template.is_copy
                && lowered_fields.iter().all(|(_, fty)| {
                    fty.is_copy_type_with_defs(Some(&module.enum_defs), Some(&module.copy_structs))
                });
            if is_copy_ok {
                module.copy_structs.insert(mangled_name.clone());
            }
            module
                .add_struct_def(mangled_name.clone(), lowered_fields)
                .ok();
            // Carry over defaults from the template (defaults are typically literals).
            if let Some(template_defaults) = module.struct_defaults.get(&base_name).cloned() {
                module
                    .struct_defaults
                    .insert(mangled_name, template_defaults);
            }
        }
    }

    recursive::fill_definitions(&mut module, &ast.structs)?;

    // 2b. Register trait definitions so `dyn Trait` IR types can be resolved
    // and vtables can be emitted at codegen. Generic traits (`trait Container[T]`,
    // `trait Mappable[F[_]]`) also record their type/HKT parameters.
    for t in &ast.traits {
        let mut trait_subs: HashMap<String, IrType> = HashMap::new();
        let mut trait_type_params: Vec<String> = Vec::new();
        let mut trait_hkt_params: Vec<String> = Vec::new();
        for gp in &t.type_params {
            match gp {
                crate::parser::ast::AstGenericParam::Type(name, _, _) => {
                    trait_type_params.push(name.clone());
                    trait_subs.insert(name.clone(), IrType::TypeParam(name.clone()));
                }
                crate::parser::ast::AstGenericParam::Hkt(name, _, _, _) => {
                    trait_hkt_params.push(name.clone());
                    trait_subs.insert(name.clone(), IrType::TypeParam(name.clone()));
                }
                crate::parser::ast::AstGenericParam::Const { name, .. } => {
                    trait_type_params.push(name.clone());
                    trait_subs.insert(name.clone(), IrType::TypeParam(name.clone()));
                }
            }
        }
        let mut methods: Vec<TraitMethodSig> = Vec::new();
        for m in &t.methods {
            CURRENT_TRAIT_METHODS.with(|all| {
                let key = (t.name.name.clone(), m.name.name.clone());
                all.borrow_mut().insert(key, m.clone())
            });
            // A method whose types, `self` aside, name `Self` or an associated
            // type (`Self::Item`) has types only an impl fixes: it is not
            // callable through `dyn`. `twin() -> Self` gave a `dyn` value read
            // as the record it was not.
            let others = m.params.iter().filter(|p| p.name.name != "self");
            if std::iter::once(&m.return_ty)
                .chain(others.map(|p| &p.ty))
                .any(names_own_type)
            {
                DYN_UNCALLABLE.with(|d| {
                    d.borrow_mut()
                        .insert((t.name.name.clone(), m.name.name.clone()))
                });
                continue;
            }
            methods.push(TraitMethodSig {
                name: m.name.name.clone(),
                params: m
                    .params
                    .iter()
                    .map(|p| resolve_ast_type_with_subs(&p.ty, &trait_subs, &module))
                    .collect::<Result<_, _>>()?,
                ret: Box::new(resolve_ast_type_with_subs(
                    &m.return_ty,
                    &trait_subs,
                    &module,
                )?),
            });
        }
        if !trait_type_params.is_empty() || !trait_hkt_params.is_empty() {
            module.add_generic_trait_def(
                t.name.name.clone(),
                trait_type_params,
                trait_hkt_params,
                methods.clone(),
            );
        }
        module.add_trait_def(t.name.name.clone(), methods);
    }
    // The payloads of choices, now that every record has its fields and every
    // trait its methods. Lowered before them, `Many(list<Pair<i64>>)` held a
    // record of a made-up name, and no value was one.
    for e in &ast.enums {
        let payload = |types: &[AstType]| -> Result<Vec<IrType>, LowerError> {
            let types = types.iter();
            types.map(|t| lower_type_with_structs(t, &module)).collect()
        };
        let variants = e.variants.iter().map(|v| payload(&v.fields));
        let payloads = variants.collect::<Result<Vec<_>, _>>()?;
        if let Some((_, fields)) = module.enum_defs.get_mut(&e.name.name) {
            *fields = payloads;
        }
    }
    // Record fields have resolved trait names. Fill in the method lists
    // now that vtable layouts are available.
    let traits = module.trait_defs().clone();
    for fields in module.struct_defs.values_mut() {
        for (_, field_ty) in fields.iter_mut() {
            fill_trait_object_methods(field_ty, &traits);
        }
    }
    recursive::link_definitions(&module);
    // 2c. Register impl methods so trait_object codegen can find the concrete
    // mangled function name for each `(trait, concrete_struct, method)` triple.
    for impl_def in &ast.impls {
        if impl_def.trait_name.is_empty() {
            continue;
        }
        // Skip blanket impls — they're monomorphized later based on known concrete types.
        if !impl_def.generic_params.is_empty() {
            continue;
        }
        let trait_name = impl_def.trait_name.clone();
        let (concrete, key) = impl_names(impl_def, &module)?;
        for method in &impl_def.methods {
            let mangled = format!("{}__{key}__{}", impl_def.trait_name, method.name.name);
            module.add_trait_impl_method(
                trait_name.clone(),
                concrete.clone(),
                method.name.name.clone(),
                mangled,
            );
        }
    }

    // Validate all `copy record` definitions: every field must be `Copy` and
    // a `copy record` cannot implement `Drop`.
    for s in &ast.structs {
        if !s.is_copy || !s.type_params.is_empty() {
            continue;
        }
        let has_drop = module
            .trait_impl_methods
            .get("Drop")
            .is_some_and(|impls| impls.iter().any(|(ty, _, _)| ty == &s.name.name));
        if has_drop {
            return Err(LowerError::rich(
                "E0204",
                crate::diagnostics::Diagnostic::error(format!(
                    "`copy record {}` cannot implement `Drop`",
                    s.name.name
                ))
                .with_primary_span(s.name.span.start.0, s.name.span.end.0, None)
                .with_help("remove `copy` so this resource record has move ownership and deterministic Drop"),
            ));
        }
        if let Some(fields) = module.struct_defs.get(&s.name.name) {
            for (fname, fty) in fields {
                if !fty.is_copy_type_with_defs(Some(&module.enum_defs), Some(&module.copy_structs))
                {
                    return Err(LowerError::rich(
                        "E0204",
                        crate::diagnostics::Diagnostic::error(format!(
                            "`copy record {}` cannot contain non-Copy field `{fname}` of type `{fty}`",
                            s.name.name
                        ))
                        .with_primary_span(s.name.span.start.0, s.name.span.end.0, None)
                        .with_help("use `record` instead of `copy record` and duplicate explicitly via `.clone()`"),
                    ));
                }
            }
        }
    }

    // 3. Pre-collect function return types so call sites get concrete types.
    // Generic functions (with type_params) are excluded from fn_sigs; they're
    // monomorphized on demand during lower_call.
    let mut fn_sigs: HashMap<String, IrType> = HashMap::new();
    // Functions declared `-> Infer`, typed once the checker has solved them.
    let mut inferred_returns: Vec<crate::parser::ast::AstFunction> = Vec::new();
    // Names this program actually defines.
    //
    // Distinct from `fn_sigs`, which is pre-populated below with builtin return
    // types (println, print, sleep_ms, ...) so call sites get concrete types.
    // That makes `fn_sigs` useless for answering "did the user write this?",
    // which is what deciding a builtin shadow requires.
    let mut user_fn_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut generic_fn_map: HashMap<String, crate::parser::ast::AstFunction> = HashMap::new();
    let mut fn_defaults_map: HashMap<String, Vec<Option<crate::parser::ast::AstExpr>>> =
        HashMap::new();
    // Program state: registered before any function is lowered, so every
    // read and write of a state variable lowers to the state builtins.
    let state_init = register_program_state(ast, &mut module)?;

    // Declared parameter names, in order, for every function in the program.
    // Used to resolve named arguments `f(w = 3, h = 4)` to positional slots.
    // Kept separate from `fn_defaults`, which is only populated for functions
    // that actually have defaults.
    let mut fn_param_names_map: HashMap<String, Vec<String>> = HashMap::new();
    // Declared parameter types, used to coerce a concrete value to a trait
    // object at a call site. Built from the AST rather than read back from
    // `IrModule`, because a callee defined later in the file has not been
    // lowered yet when its caller is.
    let mut fn_param_types_map: HashMap<String, Vec<IrType>> = HashMap::new();
    let mut shared_ref_params_map: HashMap<String, Vec<bool>> = HashMap::new();
    let generic_methods = instances::generic_methods(&ast.impls);
    for func in (ast.functions.iter())
        .chain(state_init.iter())
        .chain(&generic_methods)
    {
        shared_ref_params_map.insert(
            func.name.name.clone(),
            func.params
                .iter()
                .map(|p| is_shared_ref_ast_ty(&p.ty))
                .collect(),
        );
        user_fn_names.insert(func.name.name.clone());
        let _code = code_of(&func.name.name);
        if func.type_params.is_empty() {
            // `-> Infer` (the REPL's wrappers): the checker solves it from
            // the body, below; until then the function has no signature.
            if is_inferred_return(&func.return_ty) {
                inferred_returns.push(func.clone());
            } else {
                let mut ret_ty = lower_type_with_structs(&func.return_ty, &module)?;
                if func.is_async {
                    ret_ty = IrType::Task(Box::new(ret_ty));
                }
                fn_sigs.insert(func.name.name.clone(), ret_ty);
            }
        } else {
            generic_fn_map.insert(func.name.name.clone(), func.clone());
        }
        // Also store const fn bodies so we can evaluate calls at compile time.
        if func.is_const {
            generic_fn_map.insert(func.name.name.clone(), func.clone());
        }
        fn_param_names_map.insert(
            func.name.name.clone(),
            func.params.iter().map(|p| p.name.name.clone()).collect(),
        );
        fn_param_types_map.insert(
            func.name.name.clone(),
            func.params
                .iter()
                .map(|p| lower_type_with_structs(&p.ty, &module))
                .collect::<Result<_, _>>()?,
        );
        if func.params.iter().any(|p| p.default.is_some()) {
            fn_defaults_map.insert(
                func.name.name.clone(),
                func.params.iter().map(|p| p.default.clone()).collect(),
            );
        }
    }
    let generic_fns = std::rc::Rc::new(generic_fn_map);
    CURRENT_USER_FNS.with(|u| {
        // An operation the program handles is its own, even where a built-in
        // has its name: a handler for `pow` answered nothing, as every call
        // of `pow` was the built-in's.
        user_fn_names.extend(handlers::handled_operations(ast));
        *u.borrow_mut() = user_fn_names;
    });
    CURRENT_PRIVATE_ITEMS.with(|p| {
        *p.borrow_mut() = ast.private_items.clone();
    });
    CURRENT_FN_ASTS.with(|m| {
        let mut map = m.borrow_mut();
        map.clear();
        for func in &ast.functions {
            if func.type_params.is_empty() {
                map.insert(func.name.name.clone(), func.clone());
            }
        }
    });
    let fn_defaults = std::rc::Rc::new(fn_defaults_map);
    let fn_param_names = std::rc::Rc::new(fn_param_names_map);
    let fn_param_types = std::rc::Rc::new(fn_param_types_map);
    // The REPL's `-> Infer` wrappers: known by name to the checker though
    // they have no signature until their bodies have been checked.
    let inferred_fns = std::rc::Rc::new(
        inferred_returns
            .iter()
            .map(|f| f.name.name.clone())
            .collect::<std::collections::HashSet<_>>(),
    );

    // Pre-populate built-in / runtime function return types so call sites
    // get concrete types.
    fn_sigs
        .entry("println".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("print".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("eprintln".into())
        .or_insert(IrType::Scalar(DType::I64));

    fn_sigs
        .entry("sleep_ms".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("exit".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("len".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("str_len".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("assert".into())
        .or_insert(IrType::Scalar(DType::I64));
    fn_sigs
        .entry("iris_eval".into())
        .or_insert(IrType::ResultType(
            Box::new(IrType::Str),
            Box::new(IrType::Str),
        ));
    fn_sigs
        .entry("reflect_eval".into())
        .or_insert(IrType::ResultType(
            Box::new(IrType::Str),
            Box::new(IrType::Str),
        ));
    fn_sigs
        .entry("iris_eval_i64".into())
        .or_insert(IrType::ResultType(
            Box::new(IrType::Scalar(DType::I64)),
            Box::new(IrType::Str),
        ));
    fn_sigs
        .entry("reflect_eval_i64".into())
        .or_insert(IrType::ResultType(
            Box::new(IrType::Scalar(DType::I64)),
            Box::new(IrType::Str),
        ));
    fn_sigs
        .entry("iris_validate".into())
        .or_insert(IrType::Scalar(DType::Bool));
    fn_sigs
        .entry("reflect_validate".into())
        .or_insert(IrType::Scalar(DType::Bool));
    fn_sigs
        .entry("iris_reflection_available".into())
        .or_insert(IrType::Scalar(DType::Bool));
    fn_sigs
        .entry("reflect_available".into())
        .or_insert(IrType::Scalar(DType::Bool));

    // 3b. Share global const definitions prepared above with function lowerers.
    let const_defs: std::rc::Rc<HashMap<String, AstExpr>> = std::rc::Rc::new(
        ast.consts
            .iter()
            .map(|c| (c.name.name.clone(), typed_constant(c)))
            .collect(),
    );

    // 3c. Process impl blocks — register mangled method names in fn_sigs and build
    // the trait dispatch table (method_name → [(dispatch_type, mangled_fn_name)]).
    // Mangling:
    //   - `impl Trait for Type { def method }` → `Trait__Type__method`
    //   - `impl Type { def method }` (trait_name == "") → `Type__method`
    let mut trait_dispatch_map: HashMap<String, Vec<(IrType, String)>> = HashMap::new();
    let mut struct_method_map: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut impl_fns: Vec<crate::parser::ast::AstFunction> = Vec::new();
    let mut blanket_templates: Vec<(String, String, crate::parser::ast::AstFunction)> = Vec::new();
    // Impl methods' parameter types, `self` included, keyed by the same
    // mangled names: the source checker judges the arguments of a method call
    // by these. A type that does not resolve is lowering's to reject; such a
    // method is left out.
    let mut impl_method_param_types: HashMap<String, Vec<IrType>> = HashMap::new();
    for impl_def in &ast.impls {
        // A generic *target* -- `impl[T] Show for list<T>` -- is not a blanket
        // impl. A blanket impl enumerates the concrete types satisfying a bound
        // and emits one copy per type; here the parameter belongs to the target
        // container, and the method body is usually indifferent to it
        // (`list_len(self)` works for any element type). Registering it once
        // against `list<_>` and letting dispatch match on the constructor is
        // both correct and far cheaper than an instantiation per element type.
        //
        // Without this the blanket path caught it, searched for concrete types
        // satisfying a bound it does not have, found none, and emitted nothing.
        // See known-issues #38.
        let target_is_generic = impl_def.target_ty.is_some() && !impl_def.generic_params.is_empty();

        // Handle blanket impls: monomorphize for each known concrete type.
        if !impl_def.generic_params.is_empty()
            && !impl_def.trait_name.is_empty()
            && !target_is_generic
        {
            // Find the type param name (e.g., "T" in `impl[T where T: Show]`).
            if let crate::parser::ast::AstGenericParam::Type(ref tp_name, ref bounds, _) =
                &impl_def.generic_params[0]
            {
                // Find all concrete types that satisfy the required trait bounds.
                // We use trait_impl_methods to find types implementing each bound.
                let mut candidate_types: Option<Vec<String>> = None;
                for bound_trait in bounds {
                    let types_for_bound: Vec<String> = module
                        .trait_impl_methods()
                        .get(bound_trait)
                        .map(|entries| {
                            entries
                                .iter()
                                .map(|(cty, _, _)| cty.clone())
                                .collect::<std::collections::HashSet<_>>()
                                .into_iter()
                                .collect()
                        })
                        .unwrap_or_default();
                    candidate_types = Some(match candidate_types {
                        Some(prev) => prev
                            .into_iter()
                            .filter(|t| types_for_bound.contains(t))
                            .collect(),
                        None => types_for_bound,
                    });
                }
                // If no bounds specified, skip (can't determine concrete types).
                let concrete_types = candidate_types.unwrap_or_default();
                // If bounds exist but no concrete types found yet, also add all types in the module.
                let concrete_types = if concrete_types.is_empty() && !bounds.is_empty() {
                    // Fallback: try all known struct/enum types.
                    module.struct_defs.keys().cloned().collect::<Vec<_>>()
                } else {
                    concrete_types
                };

                for method in &impl_def.methods {
                    let template_name = format!(
                        "{}__blanket_{}__{}",
                        impl_def.trait_name, tp_name, method.name.name
                    );
                    let mut template_subs: HashMap<String, IrType> = HashMap::new();
                    template_subs.insert(tp_name.clone(), IrType::TypeParam(tp_name.clone()));
                    template_subs.insert("Self".to_owned(), IrType::TypeParam(tp_name.clone()));
                    template_subs.insert("self".to_owned(), IrType::TypeParam(tp_name.clone()));

                    let mut ret_ty =
                        resolve_ast_type_with_subs(&method.return_ty, &template_subs, &module)?;
                    if method.is_async {
                        ret_ty = IrType::Task(Box::new(ret_ty));
                    }
                    fn_sigs.insert(template_name.clone(), ret_ty);

                    let mut template_ast = method.clone();
                    template_ast.name.name = template_name.clone();
                    template_ast.type_params.clear();
                    for param in &mut template_ast.params {
                        if param.name.name == "self" {
                            if let crate::parser::ast::AstType::Named(ref n, _) = param.ty {
                                if n == tp_name || n == "self" || n == "Self" {
                                    param.ty = crate::parser::ast::AstType::Named(
                                        tp_name.clone(),
                                        param.ty.span(),
                                    );
                                }
                            }
                        }
                    }

                    let lowered_params: Option<Vec<IrType>> = template_ast
                        .params
                        .iter()
                        .map(|p| resolve_ast_type_with_subs(&p.ty, &template_subs, &module).ok())
                        .collect();
                    if let Some(types) = lowered_params {
                        impl_method_param_types.insert(template_name.clone(), types);
                    }
                    note_method_file(&template_name, &impl_def.file);
                    CURRENT_METHOD_ASTS.with(|m| {
                        let ast = template_ast.clone();
                        m.borrow_mut().insert(template_name.clone(), ast);
                    });
                    blanket_templates.push((template_name.clone(), tp_name.clone(), template_ast));

                    for concrete_ty_name in &concrete_types {
                        let concrete_ir = type_name_to_ir_type(concrete_ty_name, &module)
                            .ok_or_else(|| unknown_impl_type(concrete_ty_name, impl_def.span))?;
                        module.add_trait_impl_method(
                            impl_def.trait_name.clone(),
                            concrete_ty_name.clone(),
                            method.name.name.clone(),
                            template_name.clone(),
                        );
                        trait_dispatch_map
                            .entry(method.name.name.clone())
                            .or_default()
                            .push((concrete_ir, template_name.clone()));
                    }
                }
                continue; // Skip the normal (non-generic) path below.
            }
        }
        // Normal (non-blanket) impl processing.
        //
        // If the trait itself declares generic parameters (`trait Container[T]`,
        // `trait Mappable[F[_]]`), validate `trait_args` arity and instantiate a
        // concrete `Trait__Args` definition in `module.trait_defs`.
        if let Some(gtrait) = module
            .generic_trait_defs()
            .get(&impl_def.trait_name)
            .cloned()
        {
            let expected = gtrait.type_params.len() + gtrait.hkt_params.len();
            if !impl_def.trait_args.is_empty() && impl_def.trait_args.len() != expected {
                return Err(LowerError::TypeMismatch {
                    expected: format!(
                        "{} generic argument(s) for trait '{}'",
                        expected, impl_def.trait_name
                    ),
                    found: format!("{}", impl_def.trait_args.len()),
                    span: impl_def.span,
                });
            }
            if impl_def.trait_args.len() == expected && expected > 0 {
                let mut t_subs: HashMap<String, IrType> = HashMap::new();
                let mut h_subs: HashMap<String, String> = HashMap::new();
                let mut mangled_args: Vec<String> = Vec::new();
                for (i, arg_ast) in impl_def.trait_args.iter().enumerate() {
                    let arg_ir = lower_type_with_structs(arg_ast, &module)?;
                    mangled_args.push(mangle_ir_type(&arg_ir));
                    if i < gtrait.type_params.len() {
                        t_subs.insert(gtrait.type_params[i].clone(), arg_ir);
                    } else {
                        let h_idx = i - gtrait.type_params.len();
                        let ctor_name = match arg_ast {
                            AstType::Named(n, _) => n.clone(),
                            AstType::List(_, _) => "list".to_owned(),
                            AstType::Option(_, _) => "option".to_owned(),
                            AstType::Map(_, _, _) => "map".to_owned(),
                            _ => mangle_ir_type(&arg_ir),
                        };
                        h_subs.insert(gtrait.hkt_params[h_idx].clone(), ctor_name);
                    }
                }
                let concrete_trait = format!("{}__{}", impl_def.trait_name, mangled_args.join("_"));
                let concrete_sigs: Vec<TraitMethodSig> = gtrait
                    .methods
                    .iter()
                    .map(|sig| TraitMethodSig {
                        name: sig.name.clone(),
                        params: sig
                            .params
                            .iter()
                            .map(|p| {
                                crate::pass::mono::substitute_ir_type_with_hkt(
                                    p,
                                    &t_subs,
                                    &h_subs,
                                    &module.struct_defs,
                                )
                            })
                            .collect(),
                        ret: Box::new(crate::pass::mono::substitute_ir_type_with_hkt(
                            &sig.ret,
                            &t_subs,
                            &h_subs,
                            &module.struct_defs,
                        )),
                    })
                    .collect();
                module.add_trait_def(concrete_trait.clone(), concrete_sigs);
                if !target_is_generic {
                    let (concrete, key) = impl_names(impl_def, &module)?;
                    for method in &impl_def.methods {
                        let mangled =
                            format!("{}__{key}__{}", impl_def.trait_name, method.name.name);
                        module.add_trait_impl_method(
                            concrete_trait.clone(),
                            concrete.clone(),
                            method.name.name.clone(),
                            mangled,
                        );
                    }
                }
            }
        }
        // Build type-parameter markers for `impl[T, ...]` so generic parameters
        // on the impl header never accidentally resolve to brought types.
        let impl_tp_subs: HashMap<String, IrType> =
            split_generic_param_names(&impl_def.generic_params)
                .0
                .into_iter()
                .map(|tp| {
                    let marker = IrType::Struct {
                        name: tp.clone(),
                        fields: Vec::new().into(),
                    };
                    (tp, marker)
                })
                .collect();

        //
        // A target carrying type arguments dispatches on the whole type, so
        // `impl Show for list<i64>` registers `IrType::List(I64)` rather than
        // dispatching on the bare name `list`.
        let dispatch_ty = match &impl_def.target_ty {
            Some(t) if !impl_tp_subs.is_empty() => {
                resolve_ast_type_with_subs(t, &impl_tp_subs, &module)?
            }
            Some(t) => lower_type_with_structs(t, &module)?,
            None => type_name_to_ir_type(&impl_def.type_name, &module)
                .ok_or_else(|| unknown_impl_type(&impl_def.type_name, impl_def.span))?,
        };
        // The mangled name has to include the arguments, or two impls of one
        // trait at different element types would collide on a single symbol --
        // `Show__list__fmt` for both `list<i64>` and `list<str>`.
        let impl_type_key = match (&impl_def.target_ty, &dispatch_ty) {
            // The type's own methods are found by its name.
            (Some(_), IrType::Struct { name, .. }) if impl_def.trait_name.is_empty() => {
                name.clone()
            }
            (Some(_), of) => format!("{}_{}", impl_def.type_name, mangle_ir_type(of)),
            (None, _) => impl_def.type_name.clone(),
        };
        let mut generic_methods = Vec::new();
        for method in &impl_def.methods {
            if instances::is_generic_function(impl_def, method) {
                continue; // One of `instances::generic_methods`.
            }
            let mangled = if impl_def.trait_name.is_empty() {
                // Standalone struct method: `TypeName__method`
                format!("{}__{}", impl_type_key, method.name.name)
            } else {
                // Trait impl: `TraitName__TypeName__method`
                format!(
                    "{}__{}__{}",
                    impl_def.trait_name, impl_type_key, method.name.name
                )
            };
            let mut ret_ty = if !impl_tp_subs.is_empty() {
                resolve_ast_type_with_subs(&method.return_ty, &impl_tp_subs, &module)?
            } else {
                lower_type_with_structs(&method.return_ty, &module)?
            };
            if method.is_async {
                ret_ty = IrType::Task(Box::new(ret_ty));
            }
            fn_sigs.insert(mangled.clone(), ret_ty);
            if impl_def.trait_name.is_empty() {
                // Register in struct_method_map for obj.method() dispatch.
                struct_method_map
                    .entry(impl_def.type_name.clone())
                    .or_default()
                    .insert(method.name.name.clone(), mangled.clone());
            } else {
                trait_dispatch_map
                    .entry(method.name.name.clone())
                    .or_default()
                    .push((dispatch_ty.clone(), mangled.clone()));
            }
            // Build a renamed copy of the method for lowering.
            // Replace bare `self` param type with the concrete struct type.
            let mut renamed = method.clone();
            renamed.name.name = mangled;
            for param in &mut renamed.params {
                if param.name.name == "self" {
                    let target_self_ty = impl_def.target_ty.clone().unwrap_or_else(|| {
                        AstType::Named(impl_def.type_name.clone(), param.ty.span())
                    });
                    match &param.ty {
                        AstType::Ref(inner, sp) if matches!(inner.as_ref(), AstType::Named(n, _) if n == "self" || n == "Self") =>
                        {
                            param.ty = AstType::Ref(Box::new(target_self_ty), *sp);
                            continue;
                        }
                        AstType::RefMut(inner, sp) if matches!(inner.as_ref(), AstType::Named(n, _) if n == "self" || n == "Self") =>
                        {
                            param.ty = AstType::RefMut(Box::new(target_self_ty), *sp);
                            continue;
                        }
                        _ => {}
                    }
                    // `self: &list<T>` says it all; a `&` there was lost, and
                    // the method took its receiver.
                    if matches!(&param.ty, AstType::Named(n, _) if n == "self" || n == "Self") {
                        param.ty = target_self_ty;
                    }
                }
            }
            note_method_file(&renamed.name.name, &impl_def.file);
            CURRENT_METHOD_ASTS.with(|m| {
                let declared = crate::parser::ast::AstFunction {
                    params: renamed.params.clone(),
                    ..method.clone()
                };
                m.borrow_mut().insert(renamed.name.name.clone(), declared);
            });
            if target_is_generic {
                generic_methods.push((method.name.name.clone(), renamed));
                continue;
            }
            shared_ref_params_map.insert(
                renamed.name.name.clone(),
                renamed
                    .params
                    .iter()
                    .map(|p| is_shared_ref_ast_ty(&p.ty))
                    .collect(),
            );
            let lowered_params: Option<Vec<IrType>> = renamed
                .params
                .iter()
                .map(|p| {
                    if !impl_tp_subs.is_empty() {
                        resolve_ast_type_with_subs(&p.ty, &impl_tp_subs, &module).ok()
                    } else {
                        lower_type_with_structs(&p.ty, &module).ok()
                    }
                })
                .collect();
            if let Some(types) = lowered_params {
                impl_method_param_types.insert(renamed.name.name.clone(), types);
            }
            impl_fns.push(renamed);
        }
        if let (true, Some(target)) = (target_is_generic, &impl_def.target_ty) {
            instances::register(instances::GenericImpl {
                trait_name: impl_def.trait_name.clone(),
                params: impl_def.generic_params.clone(),
                target: target.clone(),
                methods: generic_methods,
            });
        }
    }
    let trait_dispatch = std::rc::Rc::new(trait_dispatch_map);
    let impl_method_param_types = std::rc::Rc::new(impl_method_param_types);
    // struct_method_map is only used for mangling; the mangled names are already in fn_sigs.
    let _ = struct_method_map;

    // 3d. Collect extern function declarations so call sites can emit CallExtern.
    for ext in &ast.extern_fns {
        if module.extern_fns.iter().any(|e| e.name == ext.name.name) {
            continue;
        }
        let param_types: Vec<IrType> = ext
            .params
            .iter()
            .map(|p| lower_type_with_structs(&p.ty, &module))
            .collect::<Result<_, _>>()?;
        let ret_ty = lower_type_with_structs(&ext.ret_ty, &module)?;
        // Register in fn_sigs so lower_call resolves the correct return type.
        fn_sigs.insert(ext.name.name.clone(), ret_ty.clone());
        module.extern_fns.push(crate::ir::module::IrExternFn {
            name: ext.name.name.clone(),
            param_types,
            ret_ty,
            abi: ext.abi.clone(),
            link_lib: ext.link_lib.clone(),
        });
    }

    // 3e. Collect effect declarations and register their operations into fn_sigs and extern_fns.
    for eff in &ast.effects {
        for op in &eff.operations {
            let param_types: Vec<IrType> = op
                .params
                .iter()
                .map(|p| lower_type_with_structs(&p.ty, &module))
                .collect::<Result<_, _>>()?;
            let ret_ty = lower_type_with_structs(&op.ret_ty, &module)?;
            fn_sigs.insert(op.name.name.clone(), ret_ty.clone());
            if !module.extern_fns.iter().any(|e| e.name == op.name.name) {
                module.extern_fns.push(crate::ir::module::IrExternFn {
                    name: op.name.name.clone(),
                    param_types,
                    ret_ty,
                    abi: Some("C".to_string()),
                    link_lib: None,
                });
            }
        }
    }

    // 3f. Build the HIR: resolve every value name and register every
    // expression (src/hir). The source checker then runs on the HIR -- stage
    // 5 on stage 4, as rustc does -- and its report is absorbed into it.
    // Lowering reads types and solved `-> Infer` returns from the HIR.
    let (hir, thir) = {
        let registries = typeck::Registries {
            module: &module,
            fn_sigs: &fn_sigs,
            fn_param_types: &fn_param_types,
            fn_param_names: &fn_param_names,
            fn_defaults: &fn_defaults,
            generic_fns: &generic_fns,
            const_defs: &const_defs,
            trait_dispatch: &trait_dispatch,
            inferred_fns: &inferred_fns,
            method_param_types: &impl_method_param_types,
        };
        let mut hir = crate::hir::build::build(ast, &registries);
        if typeck::enabled() {
            let report = typeck::check(&hir, &registries);
            hir.absorb(&report);
            typeck::publish(report);
        }
        crate::hir::install(&hir);
        if crate::hir::mode().as_deref() == Some("report") {
            hir.report(module_name);
        }
        // 3g. THIR: the typed, desugared tree over the HIR. It is built on
        // every compile, audited by `IRIS_THIR=report|check`, and installed as
        // lowering's type/fact source. The AST body walk remains for control
        // flow and the forms THIR keeps source-shaped. See src/thir/mod.rs.
        let thir = std::rc::Rc::new(crate::thir::build::build(&hir, &registries));
        crate::thir::install(std::rc::Rc::clone(&thir));
        crate::lower::mono::install();
        if crate::thir::mode().as_deref() == Some("report") {
            thir.report(module_name);
        }
        (hir, thir)
    };
    // A function declared `-> Infer` returns what its body solves to.
    let mut undetermined = Vec::new();
    for func in &inferred_returns {
        match typeck::solved_return(&func.name.name) {
            Some(ret) if func.is_async => {
                fn_sigs.insert(func.name.name.clone(), IrType::Task(Box::new(ret)));
            }
            Some(ret) => {
                fn_sigs.insert(func.name.name.clone(), ret);
            }
            None => undetermined.push(func),
        }
    }

    // Merge impl method parameter types into `fn_param_types` so `&mut` call-site
    // coercion works uniformly for free functions and inherent/trait methods.
    let mut fn_param_types_merged = (*fn_param_types).clone();
    for (k, v) in impl_method_param_types.iter() {
        fn_param_types_merged
            .entry(k.clone())
            .or_insert_with(|| v.clone());
    }
    let fn_param_types = std::rc::Rc::new(fn_param_types_merged);
    CURRENT_MUT_SELF_METHODS.with(|m| {
        let mut m = m.borrow_mut();
        m.clear();
        for (mangled, types) in impl_method_param_types.iter() {
            if matches!(types.first(), Some(IrType::MutRef(_))) {
                let method = mangled.rsplit("__").next().unwrap_or(mangled);
                m.insert(method.to_string());
            }
        }
    });
    CURRENT_SHARED_REF_PARAMS.with(|m| {
        *m.borrow_mut() = shared_ref_params_map;
    });

    // Shared monomorphization state across all top-level function lowerings.
    let mono_cache = std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashSet::new()));
    let mono_sigs = std::rc::Rc::new(std::cell::RefCell::new(HashMap::new()));
    // Shared lambda counter across all top-level function lowerings ensures unique names.
    let lambda_counter = std::rc::Rc::new(std::cell::Cell::new(FIRST_CLOSURE.take()));

    // The checker does not know what every builtin gives (`read_line()`,
    // `list_map(..)`). The body's own type then decides, as a closure's does.
    while !undetermined.is_empty() {
        let mut failed = Vec::new();
        for func in &undetermined {
            // What this makes is thrown away, so the caches are its own.
            let lowered = lower_function_with_generics(
                &returning_its_body(func),
                &module,
                &fn_sigs,
                &const_defs,
                generic_fns.clone(),
                Default::default(),
                Default::default(),
                trait_dispatch.clone(),
                fn_defaults.clone(),
                fn_param_names.clone(),
                fn_param_types.clone(),
                Default::default(),
            );
            match lowered {
                Ok((_, lifted)) if !func.is_async && !lifted.is_empty() => {
                    let body = &lifted[lifted.len() - 1];
                    fn_sigs.insert(func.name.name.clone(), body.return_ty.clone());
                }
                Ok(_) => failed.push((*func, undetermined_return(func))),
                Err(error) => failed.push((*func, error)),
            }
        }
        // One may call another, whose type is known only now.
        if failed.len() == undetermined.len() {
            let mut errors = typeck::take_errors();
            if errors.is_empty() {
                errors = failed.into_iter().map(|(_, error)| error).take(1).collect();
            }
            return Err(match errors.len() {
                1 => errors.pop().expect("one error"),
                _ => LowerError::Multiple(errors),
            });
        }
        undetermined = failed.into_iter().map(|(func, _)| func).collect();
    }

    // 3h. Lower blanket-impl methods and HKT generic functions once into
    // `module.generic_templates` so `MonoPass` instantiates them lazily.
    for (template_name, tp_name, template_ast) in blanket_templates {
        let mut template_subs = HashMap::new();
        template_subs.insert(tp_name.clone(), IrType::TypeParam(tp_name.clone()));
        template_subs.insert("Self".to_owned(), IrType::TypeParam(tp_name.clone()));
        if let Ok((ir_fn, lifted)) = lower_function_with_generics_and_subs(
            &template_ast,
            &module,
            &fn_sigs,
            &const_defs,
            generic_fns.clone(),
            mono_cache.clone(),
            mono_sigs.clone(),
            template_subs,
            trait_dispatch.clone(),
            fn_defaults.clone(),
            fn_param_names.clone(),
            fn_param_types.clone(),
            lambda_counter.clone(),
        ) {
            module.add_generic_template(template_name, vec![tp_name], ir_fn);
            for lf in lifted {
                let _ = module.add_function(lf);
            }
        }
    }
    for func in &ast.functions {
        let has_hkt = func
            .type_params
            .iter()
            .any(|p| matches!(p, crate::parser::ast::AstGenericParam::Hkt(..)));
        let has_const = func
            .type_params
            .iter()
            .any(|p| matches!(p, crate::parser::ast::AstGenericParam::Const { .. }));
        if !has_hkt || has_const || func.is_const {
            continue;
        }
        let mut type_params = Vec::new();
        let mut hkt_params = Vec::new();
        let mut template_subs = HashMap::new();
        for gp in &func.type_params {
            match gp {
                crate::parser::ast::AstGenericParam::Type(n, _, _) => {
                    type_params.push(n.clone());
                    template_subs.insert(n.clone(), IrType::TypeParam(n.clone()));
                }
                crate::parser::ast::AstGenericParam::Hkt(n, _, _, _) => {
                    hkt_params.push(n.clone());
                    template_subs.insert(n.clone(), IrType::TypeParam(n.clone()));
                }
                crate::parser::ast::AstGenericParam::Const { name, .. } => {
                    type_params.push(name.clone());
                    template_subs.insert(name.clone(), IrType::TypeParam(name.clone()));
                }
            }
        }
        let mut template_ast = func.clone();
        template_ast.type_params.clear();
        if let Ok((ir_fn, lifted)) = lower_function_with_generics_and_subs(
            &template_ast,
            &module,
            &fn_sigs,
            &const_defs,
            generic_fns.clone(),
            mono_cache.clone(),
            mono_sigs.clone(),
            template_subs,
            trait_dispatch.clone(),
            fn_defaults.clone(),
            fn_param_names.clone(),
            fn_param_types.clone(),
            lambda_counter.clone(),
        ) {
            module.add_generic_template_with_hkt(
                func.name.name.clone(),
                type_params,
                hkt_params,
                ir_fn,
            );
            for lf in lifted {
                let _ = module.add_function(lf);
            }
        }
    }

    // 4. Lower all non-generic function definitions (including impl methods).
    //
    // Each function is lowered against the signatures collected above, so an
    // error in one does not affect the others: every function's first error
    // is reported, not only the first function's.
    let mut all_lifted: Vec<crate::ir::function::IrFunction> = Vec::new();
    // Each function's lowering error, with the function's extent.
    let mut errors: Vec<(crate::parser::lexer::Span, LowerError)> = Vec::new();
    let mut lowered_any = false;
    constants::forget_made();
    for func in ast
        .functions
        .iter()
        .chain(impl_fns.iter())
        .chain(state_init.iter())
    {
        if !func.type_params.is_empty() {
            continue; // generic: lowered on demand at call sites
        }
        let lowered = lower_function_with_generics(
            func,
            &module,
            &fn_sigs,
            &const_defs,
            generic_fns.clone(),
            mono_cache.clone(),
            mono_sigs.clone(),
            trait_dispatch.clone(),
            fn_defaults.clone(),
            fn_param_names.clone(),
            fn_param_types.clone(),
            lambda_counter.clone(),
        );
        let (ir_func, lifted) = match lowered {
            Ok(done) => done,
            Err(e) => {
                errors.push((func.span, e));
                continue;
            }
        };
        module
            .add_function(ir_func)
            .map_err(|_| LowerError::DuplicateFunction {
                name: func.name.name.clone(),
                span: func.name.span,
            })?;
        all_lifted.extend(lifted);
        lowered_any = true;
    }
    // A mistake in a constant that no function needs is an error, too. What
    // this makes is thrown away, so the caches are its own.
    if lowered_any || !errors.is_empty() {
        for (extent, reader) in constants::readers_of_the_rest(ast) {
            let lowered = lower_function_with_generics(
                &reader,
                &module,
                &fn_sigs,
                &const_defs,
                generic_fns.clone(),
                Default::default(),
                Default::default(),
                trait_dispatch.clone(),
                fn_defaults.clone(),
                fn_param_names.clone(),
                fn_param_types.clone(),
                lambda_counter.clone(),
            );
            if let Err(e) = lowered {
                errors.push((extent, e));
            }
        }
    }
    // The methods of generic impls, for the types they turned out to be used
    // with. Lowering one can ask for another.
    loop {
        instances::want_destructors(module.functions().iter().chain(&all_lifted), &module)?;
        let wanted = instances::take_wanted();
        if wanted.is_empty() {
            break;
        }
        for made in wanted {
            let func = &made.function;
            if let (Some(concrete), false) = (made.concrete, made.trait_name.is_empty()) {
                module.add_trait_impl_method(
                    made.trait_name,
                    concrete,
                    made.method,
                    func.name.name.clone(),
                );
            }
            let lowered = lower_function_with_generics_and_subs(
                func,
                &module,
                &fn_sigs,
                &const_defs,
                generic_fns.clone(),
                mono_cache.clone(),
                mono_sigs.clone(),
                made.subs,
                trait_dispatch.clone(),
                fn_defaults.clone(),
                fn_param_names.clone(),
                fn_param_types.clone(),
                lambda_counter.clone(),
            );
            match lowered {
                Ok((ir_func, lifted)) => {
                    let _ = module.add_function(ir_func);
                    all_lifted.extend(lifted);
                }
                Err(e) => errors.push((func.span, e)),
            }
        }
    }
    // Compile-time assertions, judged with the functions' errors so a type
    // error in a condition is reported as that rather than as a failure.
    errors.extend(static_asserts::check(ast));
    // The source type checker's errors are the program's type errors,
    // reported whether or not lowering accepted it; in a function where it
    // found one, lowering's own error is a consequence of the same mistake
    // and is not reported as well. Lowering's errors elsewhere stand.
    let mut errors = {
        let checked = typeck::take_errors();
        let at = |e: &LowerError| {
            crate::diagnostics::error_byte_offset(&crate::error::Error::Lower(e.clone_shallow()))
        };
        let mut told: Vec<u32> = checked.iter().filter_map(at).collect();
        let by_checker = told.len();
        let mut all = checked;
        for (extent, e) in errors {
            // Every function that needs a constant lowers it, so each finds
            // the mistake in it.
            let place = at(&e);
            if told[..by_checker]
                .iter()
                .any(|b| extent.start.0 <= *b && *b < extent.end.0)
                || place.is_some_and(|p| told.contains(&p))
            {
                continue;
            }
            told.extend(place);
            all.push(e);
        }
        all.sort_by_key(|e| at(e).unwrap_or(u32::MAX));
        all
    };
    match errors.len() {
        0 => {}
        1 => return Err(errors.pop().expect("one error")),
        _ => return Err(LowerError::Multiple(errors)),
    }
    // `IRIS_HIR=check`: a valid program must have a complete HIR. Run after
    // the program's own errors have had their say, so this never masks one.
    if crate::hir::mode().as_deref() == Some("check") {
        let problems = hir.validate();
        if !problems.is_empty() {
            return Err(crate::hir::incomplete(problems));
        }
    }
    // `IRIS_THIR=check`: a valid program must have a THIR node for every
    // expression the HIR walked. Like the HIR audit, this runs only after the
    // program's own errors have been reported.
    if crate::thir::mode().as_deref() == Some("check") {
        let problems = thir.validate(&hir);
        if !problems.is_empty() {
            return Err(crate::thir::incomplete(problems));
        }
    }
    // THIR is no longer needed once lowering is done: free its thread-local
    // context and drop the owning reference so the stage does not stay alive
    // for the rest of the compile.
    crate::thir::uninstall();
    crate::lower::mono::uninstall();
    CURRENT_SHARED_REF_PARAMS.with(|m| m.borrow_mut().clear());
    if crate::lower::mono::mode().as_deref() == Some("report") {
        crate::lower::mono::report();
    }
    if crate::lower::mono::mode().as_deref() == Some("check") {
        crate::lower::mono::check()?;
    }
    // Add all lambda-lifted functions.
    for lf in all_lifted {
        let _ = module.add_function(lf);
    }

    // Post-lowering: register any concrete monomorphized structs created or
    // referenced inside functions (e.g. Box__i64 or Array__i64_3) that are not
    // yet in `module.struct_defs`.
    fn collect_concrete_structs(
        ty: &IrType,
        module: &IrModule,
        out: &mut HashMap<String, Vec<(String, IrType)>>,
    ) {
        match ty {
            IrType::Struct { name, fields } => {
                if !fields.is_empty()
                    && module.struct_def(name).is_none()
                    && !out.contains_key(name)
                {
                    out.insert(name.clone(), fields.to_vec());
                }
                for (_, fty) in fields.walk() {
                    collect_concrete_structs(fty, module, out);
                }
            }
            IrType::Array { elem, .. }
            | IrType::Slice { elem, .. }
            | IrType::Option(elem)
            | IrType::Chan(elem)
            | IrType::Task(elem)
            | IrType::Atomic(elem)
            | IrType::Mutex(elem)
            | IrType::Grad(elem)
            | IrType::Sparse(elem)
            | IrType::List(elem)
            | IrType::WeakRef(elem)
            | IrType::MutRef(elem) => collect_concrete_structs(elem, module, out),
            IrType::ResultType(a, b) | IrType::Map(a, b) => {
                collect_concrete_structs(a, module, out);
                collect_concrete_structs(b, module, out);
            }
            IrType::Tuple(elems) => {
                for e in elems {
                    collect_concrete_structs(e, module, out);
                }
            }
            IrType::Fn { params, ret } => {
                for p in params {
                    collect_concrete_structs(p, module, out);
                }
                collect_concrete_structs(ret, module, out);
            }
            _ => {}
        }
    }
    let mut extra_struct_defs: HashMap<String, Vec<(String, IrType)>> = HashMap::new();
    for func in module.functions() {
        for p in &func.params {
            collect_concrete_structs(&p.ty, &module, &mut extra_struct_defs);
        }
        collect_concrete_structs(&func.return_ty, &module, &mut extra_struct_defs);
        for ty in func.value_types.values() {
            collect_concrete_structs(ty, &module, &mut extra_struct_defs);
        }
        for block in func.blocks() {
            for instr in &block.instrs {
                if let IrInstr::MakeStruct { result_ty, .. } = instr {
                    collect_concrete_structs(result_ty, &module, &mut extra_struct_defs);
                }
            }
        }
    }
    for (name, fields) in extra_struct_defs {
        let _ = module.add_struct_def(name, fields);
    }

    recursive::ended(&ast.structs)?;
    // Lowering consumes the checker's types: nothing leaves it untyped.
    typeck::check_typed(&module)?;
    operands::check(&module)?;
    flows::check(&module)?;
    Ok(module)
}

#[derive(Clone)]
struct LoopFrame {
    pub(super) header_bb: BlockId,
    pub(super) merge_bb: BlockId,
    /// The outer variables it assigns: what both blocks take, after the
    /// counter of a `for` loop.
    pub(super) vars: Vec<String>,
    pub(super) counter: Option<loops::Counter>,
    pub(super) label: Option<String>,
    /// `drop_stack` depth on loop entry, so `break`/`continue` drop loop-body locals.
    pub(super) drop_depth: usize,
    /// `hidden` depth on loop entry: `break`/`continue` give the loop's
    /// variables on, not bindings of the same name in its body.
    pub(super) hidden_depth: usize,
}

/// What runs where a scope ends, on every way out of it.
#[derive(Clone)]
enum AtExit {
    Drop(ScopeDrop),
    /// A `defer`, with the depth of `hidden` where it was written.
    DeferAst(AstExpr, usize),
    DeferThir(crate::thir::ThirExpr, usize),
    /// The end of a `handle` block: its handlers are no longer in force.
    /// The handlers of a `handle`, with the closures of its arms.
    Handlers(Vec<ValueId>),
}

/// The variables in scope at a point.
type Variables = HashMap<String, (ValueId, IrType)>;

/// The `try` whose body is being lowered.
struct TryBody {
    catch_bb: BlockId,
    /// The error type the body's `?`s carry to the catch.
    err_ty: Option<IrType>,
    /// `drop_stack` and `hidden` depths where the body starts.
    drop_depth: usize,
    hidden_depth: usize,
    /// The blocks that jump to the catch, with the variables as they are there.
    jumps: Vec<(BlockId, Variables)>,
}

/// A value to drop where its scope ends.
#[derive(Clone)]
struct ScopeDrop {
    /// The variable, found again by its slot: it may hold another value by
    /// then. `None` for `val _ = ..` and for a value without a name.
    var: Option<(String, crate::ir::function::PlaceSlot)>,
    val: ValueId,
    ty: IrType,
}

/// A variable whose name an inner binding took, as it was at that point.
struct Hidden {
    name: String,
    var: Option<(ValueId, IrType)>,
    slot: Option<crate::ir::function::PlaceSlot>,
    cell: Option<(ValueId, IrType)>,
}

type ResolvedPlace = (
    ValueId,
    IrType,
    Option<(crate::ir::function::PlaceSlot, Vec<usize>)>,
);

/// A record a field assignment rebuilds, with the place it was loaded from.
type FieldAssignBase = (
    ValueId,
    IrType,
    (crate::ir::function::PlaceSlot, Vec<usize>),
);

struct Lowerer<'m> {
    builder: IrFunctionBuilder,
    /// Current lexical scope: name → (ValueId, IrType).
    scope: HashMap<String, (ValueId, IrType)>,
    /// Current lexical scope's IR place slots for NLL borrow checking.
    scope_slots: HashMap<String, crate::ir::function::PlaceSlot>,
    /// Stack of (header_block, merge_block, loop_var_names, label) for nested loops.
    loop_stack: Vec<LoopFrame>,
    /// Reference to the module for struct/enum type lookups.
    module: &'m IrModule,
    /// Pre-collected function return types for resolving call result types.
    fn_sigs: &'m HashMap<String, IrType>,
    /// Counter for unique lambda function names.
    lambda_counter: std::rc::Rc<std::cell::Cell<u32>>,
    /// Lambda functions to be added to the module after this function is lowered.
    lifted_fns: std::rc::Rc<std::cell::RefCell<Vec<crate::ir::function::IrFunction>>>,
    /// Tracks the concrete element type of channels (channel ValueId → elem IrType).
    /// Populated when `send(ch, val)` is first called; used by `recv(ch)` to avoid Infer.
    chan_elem_types: HashMap<ValueId, IrType>,
    /// Active type-parameter substitutions for monomorphized generic functions.
    /// Maps type param name (e.g. "T") → concrete IrType.
    type_param_subs: HashMap<String, IrType>,
    /// Generic function AST templates: function name → AstFunction.
    generic_fns: std::rc::Rc<HashMap<String, crate::parser::ast::AstFunction>>,
    /// Tracks already-monomorphized specializations (mangled names) to avoid duplication.
    mono_cache: std::rc::Rc<std::cell::RefCell<std::collections::HashSet<String>>>,
    /// Return types of monomorphized specializations (mangled name → IrType).
    mono_sigs: std::rc::Rc<std::cell::RefCell<HashMap<String, IrType>>>,
    /// Global constants available for inlining.
    const_defs: std::rc::Rc<HashMap<String, crate::parser::ast::AstExpr>>,
    /// Trait method dispatch table: method_name → [(dispatch_type, mangled_fn_name)].
    /// The dispatch_type is the IrType of the first argument used to select the impl.
    trait_dispatch: std::rc::Rc<HashMap<String, Vec<(IrType, String)>>>,
    /// Default parameter expressions: fn_name → [Option<AstExpr>] per param.
    fn_defaults: std::rc::Rc<HashMap<String, Vec<Option<crate::parser::ast::AstExpr>>>>,
    /// Declared parameter names per function, for resolving named arguments.
    fn_param_names: std::rc::Rc<HashMap<String, Vec<String>>>,
    fn_param_types: std::rc::Rc<HashMap<String, Vec<IrType>>>,
    /// Variables in the current function that are lent mutably.
    mut_borrowed_vars: MutBorrows,
    /// True when lowering a function whose source span originates in `<stdlib>`.
    in_stdlib: bool,
    /// Cell-backed locals (`name -> (cell_ptr_val, inner_elem_ty)`).
    cell_vars: HashMap<String, (ValueId, IrType)>,
    /// `&mut p.f` lends the callee a cell holding a copy of the field; each
    /// entry is the reference lent, its cell, the field's type and the place
    /// it is copied back to when the call returns (#193). A reference that
    /// is read as a plain value instead (an argument whose parameter is not
    /// `&mut`) lends nothing, and its entry is dropped.
    thir_ref_writebacks: Vec<(ValueId, ValueId, IrType, crate::thir::ThirExpr, Lendable)>,
    ast_ref_writebacks: Vec<(ValueId, ValueId, IrType, AstExpr, Lendable)>,
    /// The write of the part being assigned is recorded (`begin_part_write`).
    part_write_recorded: bool,
    /// Names given to indices computed ahead (`pin_indices_thir`).
    pinned_indices: Vec<String>,
    /// The type that the expression being lowered should give: `list()` takes
    /// its element type from it, and the branches of an `if` become it before
    /// they meet. Set with `wanting`.
    wanted: Option<control::Wanted>,
    /// Expected return type from the enclosing function (set during
    /// `Return` lowering so we can coerce returned struct values into
    /// `dyn Trait` trait objects).
    current_return_ty: Option<IrType>,
    /// The running task while lowering an `async def` body (its poll
    /// function); `await` then suspends instead of blocking.
    async_task: Option<ValueId>,
    /// When lowering inside a handler arm, the name of the resume continuation
    /// binding (e.g. `v` in `k(p) -> resume(v) => v(x)`). When `lower_call`
    /// sees a call to this name, it emits `ResumeCont` instead of a regular
    /// call instruction.
    resume_param_name: Option<String>,
    /// Monomorphized struct defs computed on-the-fly during generic function
    /// lowering.  Checked before `module.struct_def()` in field access.
    local_struct_defs: HashMap<String, Vec<(String, IrType)>>,
    /// Default values for monomorphized structs computed on-the-fly.
    /// Checked alongside `module.struct_defaults()` during struct literal lowering.
    local_struct_defaults: HashMap<String, Vec<Option<crate::parser::ast::AstExpr>>>,
    /// What runs where the open scopes end, oldest first: drops and `defer`s.
    drop_stack: Vec<AtExit>,
    /// Variables hidden by a binding of the same name in an open scope.
    hidden: Vec<Hidden>,
    /// Active explicit IR drop scope stack (`ScopeId`).
    drop_scope_stack: Vec<crate::ir::function::ScopeId>,
    /// Saved `drop_stack.len()` and `hidden.len()` per active
    /// `drop_scope_stack` entry.
    drop_scope_depths: Vec<(usize, usize)>,
    /// The innermost `try` whose body is being lowered: its `?`s go to its
    /// catch.
    try_body: Option<TryBody>,
}

impl<'m> Lowerer<'m> {
    fn resolve_unqualified_name(&self, name: &str) -> String {
        if self.scope.contains_key(name) {
            return name.to_string();
        }
        let from_fn = self.builder.func_name().to_string();
        if names_own_item(
            &from_fn,
            name,
            self.module,
            &self.generic_fns,
            &self.const_defs,
        ) {
            return name.to_string();
        }
        let hidden = |candidate: &str| builtin_name_hidden(&from_fn, name, candidate);
        for file in files_to_search(&from_fn, name) {
            let candidate = format!("{file}__{name}");
            if hidden(&candidate) {
                continue;
            }
            // A non-`pub` item of a brought module is not reachable by
            // its unqualified name from another module. The defining
            // module's own references were rewritten to the mangled name
            // during the merge, so they do not come through here and are
            // unaffected. See known-issues #13.
            if CURRENT_PRIVATE_ITEMS.with(|p| p.borrow().contains(&candidate)) {
                continue;
            }
            if self.fn_sigs.contains_key(&candidate)
                || self.mono_sigs.borrow().contains_key(&candidate)
                || self.generic_fns.contains_key(&candidate)
                || self.const_defs.contains_key(&candidate)
                || self.module.struct_def(&candidate).is_some()
                || self.module.enum_def(&candidate).is_some()
                || self.module.type_alias(&candidate).is_some()
            {
                return candidate;
            }
        }
        if !hidden(name)
            && (self.fn_sigs.contains_key(name)
                || self.mono_sigs.borrow().contains_key(name)
                || self.generic_fns.contains_key(name)
                || self.const_defs.contains_key(name)
                || self.module.struct_def(name).is_some()
                || self.module.enum_def(name).is_some()
                || self.module.type_alias(name).is_some())
        {
            return name.to_string();
        }
        // Fallback: scan all fn_sigs / const_defs / module registries for any
        // mangled candidate matching `*__name`. This handles transitive brings
        // where a dependency module internally brings another module (e.g.,
        // nn.iris does `bring std.ml` and calls `xavier_init` which becomes
        // `ml__xavier_init` after mangling).
        let suffix = format!("__{}", name);

        // Gather every candidate before choosing, rather than returning the
        // first key a `HashMap` happens to yield.
        //
        // Returning the first match made this resolution depend on the
        // per-process hash seed. With a nested generic, both `Box__i64` and
        // `Box__Box__i64` end with the same suffix, so the winner changed
        // between runs: `wrap(wrap(5))` compiled and ran correctly in about
        // half of attempts and failed type validation in the rest -- 6 of 12
        // when measured. See known-issues #21, and #17 for the same defect
        // class in LICM and capture ordering.
        //
        // Ties are broken by taking the *longest* candidate, then
        // lexicographically. Longest wins because a longer mangled name is the
        // more specific instantiation: resolving `Box__Box__i64` to `Box__i64`
        // loses a level of nesting, which is precisely the mismatch that was
        // being reported.
        let mut candidates: Vec<String> = Vec::new();
        for key in self.fn_sigs.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.mono_sigs.borrow().keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.generic_fns.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.const_defs.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.module.struct_defs.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.module.enum_defs.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        for key in self.module.type_aliases.keys() {
            if key.ends_with(&suffix) {
                candidates.push(key.clone());
            }
        }
        // This fallback exists for *transitive* brings, where the prefix of the
        // defining module is not among the current module's own bring prefixes.
        // It matched on the suffix alone, so it also resolved private items --
        // and it ran after the prefix loop, which meant refusing them there
        // achieved nothing. Filtering here is what actually enforces `pub`.
        // See known-issues #13.
        CURRENT_PRIVATE_ITEMS.with(|p| {
            let priv_set = p.borrow();
            candidates.retain(|c| !priv_set.contains(c));
        });
        // Helpers the compiler generates (`__iris_clone__list__m__Op` for
        // `.clone()` of a `list<m__Op>`) are not names a program can mean,
        // but they end in `__Op` too and, being longest, won: after a
        // `.clone()` of a record holding a `list<Op>`, `Op.Inc(1)` in a
        // brought module resolved to the clone helper and failed with
        // "cannot find `Op`" (#182).
        candidates.retain(|c| !c.starts_with("__iris_"));
        candidates.retain(|c| !hidden(c));
        if let Some(found) = the_item_meant(candidates) {
            return found;
        }
        name.to_string()
    }

    #[allow(dead_code)]
    fn new_with_lambda_state(
        builder: IrFunctionBuilder,
        module: &'m IrModule,
        fn_sigs: &'m HashMap<String, IrType>,
        lambda_counter: std::rc::Rc<std::cell::Cell<u32>>,
        lifted_fns: std::rc::Rc<std::cell::RefCell<Vec<crate::ir::function::IrFunction>>>,
    ) -> Self {
        Self::new_generic(
            builder,
            module,
            fn_sigs,
            lambda_counter,
            lifted_fns,
            HashMap::new(),
            std::rc::Rc::new(HashMap::new()),
            std::rc::Rc::new(std::cell::RefCell::new(std::collections::HashSet::new())),
            std::rc::Rc::new(std::cell::RefCell::new(HashMap::new())),
            std::rc::Rc::new(HashMap::new()),
            std::rc::Rc::new(HashMap::new()),
            std::rc::Rc::new(HashMap::new()),
            std::rc::Rc::new(HashMap::new()),
            std::rc::Rc::new(HashMap::new()),
        )
    }

    fn new_sub_lowerer(&self, builder: IrFunctionBuilder, body: Code) -> Self {
        let mut sub = Self::new_generic(
            builder,
            self.module,
            self.fn_sigs,
            self.lambda_counter.clone(),
            self.lifted_fns.clone(),
            self.type_param_subs.clone(),
            self.generic_fns.clone(),
            self.mono_cache.clone(),
            self.mono_sigs.clone(),
            self.const_defs.clone(),
            self.trait_dispatch.clone(),
            self.fn_defaults.clone(),
            self.fn_param_names.clone(),
            self.fn_param_types.clone(),
        );
        sub.local_struct_defs = self.local_struct_defs.clone();
        sub.local_struct_defaults = self.local_struct_defaults.clone();
        sub.in_stdlib = self.in_stdlib;
        // Not found for a `spawn`, a `par for` and the arm of a handler,
        // `p.inc()` with a `self: &mut P` changed nothing in them (#259).
        sub.mut_borrowed_vars = MutBorrows::of(body);
        sub
    }

    #[allow(clippy::too_many_arguments)]
    fn new_generic(
        builder: IrFunctionBuilder,
        module: &'m IrModule,
        fn_sigs: &'m HashMap<String, IrType>,
        lambda_counter: std::rc::Rc<std::cell::Cell<u32>>,
        lifted_fns: std::rc::Rc<std::cell::RefCell<Vec<crate::ir::function::IrFunction>>>,
        type_param_subs: HashMap<String, IrType>,
        generic_fns: std::rc::Rc<HashMap<String, crate::parser::ast::AstFunction>>,
        mono_cache: std::rc::Rc<std::cell::RefCell<std::collections::HashSet<String>>>,
        mono_sigs: std::rc::Rc<std::cell::RefCell<HashMap<String, IrType>>>,
        const_defs: std::rc::Rc<HashMap<String, crate::parser::ast::AstExpr>>,
        trait_dispatch: std::rc::Rc<HashMap<String, Vec<(IrType, String)>>>,
        fn_defaults: std::rc::Rc<HashMap<String, Vec<Option<crate::parser::ast::AstExpr>>>>,
        fn_param_names: std::rc::Rc<HashMap<String, Vec<String>>>,
        fn_param_types: std::rc::Rc<HashMap<String, Vec<IrType>>>,
    ) -> Self {
        Self {
            builder,
            scope: HashMap::new(),
            scope_slots: HashMap::new(),
            mut_borrowed_vars: MutBorrows::default(),
            in_stdlib: false,
            cell_vars: HashMap::new(),
            loop_stack: Vec::new(),
            module,
            fn_sigs,
            lambda_counter,
            lifted_fns,
            chan_elem_types: HashMap::new(),
            type_param_subs,
            generic_fns,
            mono_cache,
            mono_sigs,
            const_defs,
            trait_dispatch,
            fn_defaults,
            fn_param_names,
            fn_param_types,
            wanted: None,
            thir_ref_writebacks: Vec::new(),
            ast_ref_writebacks: Vec::new(),
            pinned_indices: Vec::new(),
            part_write_recorded: false,
            current_return_ty: None,
            async_task: None,
            resume_param_name: None,
            local_struct_defs: HashMap::new(),
            local_struct_defaults: HashMap::new(),
            drop_stack: Vec::new(),
            hidden: Vec::new(),
            drop_scope_stack: Vec::new(),
            drop_scope_depths: Vec::new(),
            try_body: None,
        }
    }

    /// Allocates a place slot for a newly bound variable and records it in `scope_slots`.
    fn bind_place_slot(&mut self, name: &str, val: ValueId) -> crate::ir::function::PlaceSlot {
        let slot = self.builder.alloc_place_slot(name, Some(val));
        self.scope_slots.insert(name.to_string(), slot);
        slot
    }

    /// Inserts a variable into `scope` and binds a fresh IR place slot for it.
    fn bind_scope_var(&mut self, name: impl Into<String>, val: ValueId, ty: IrType) {
        let name = name.into();
        if name == "_" {
            return;
        }
        self.hide_variable(&name);
        // Decided before the new slot is bound, which maps `val` to it.
        let source = self.builder.lasting_source(val);
        // A `&mut T` binding (a `self: &mut T` parameter calling another such
        // method) is already a cell: lending it as a receiver passes it on
        // (#194). `&mut name` of one still borrows the binding itself.
        if self
            .mut_borrowed_vars
            .needs_cell(&name, matches!(ty, IrType::MutRef(_)))
        {
            let cell = self.builder.fresh_value();
            let cell_ty = IrType::MutRef(Box::new(ty.clone()));
            self.builder.push_instr(
                IrInstr::CellNew {
                    result: cell,
                    init: val,
                    elem_ty: ty.clone(),
                },
                Some(cell_ty),
            );
            self.bind_place_slot(&name, cell);
            self.cell_vars.insert(name.clone(), (cell, ty.clone()));
        } else {
            self.cell_vars.remove(&name);
            self.bind_place_slot(&name, val);
        }
        // A cell, or a binding of a temporary, holds a fresh value each time
        // it is reached. A pattern binding in a loop (`when f(i) { err(c) =>
        // list_push(out, c) }`) is a new value on every iteration, so a move
        // of the last iteration's value must not carry around the back edge
        // (known issue #186); `val` declarations record this after this
        // call. A binding taken out of a named value (`if let some(c) =
        // maybe`) aliases it, so its moves carry over until that has a new
        // value.
        match source {
            Some(source) if !self.cell_vars.contains_key(&name) => {
                self.builder
                    .note_taken_from(self.scope_slots[&name], source);
            }
            _ => self.is_fresh(&name, val),
        }
        self.scope.insert(name, (val, ty));
    }

    /// Records that the variable `name` gets `val` here, each time the code is
    /// reached: a move of what it held on the last pass of a loop is over.
    fn is_fresh(&mut self, name: &str, val: ValueId) {
        let Some(&slot) = self.scope_slots.get(name) else {
            return;
        };
        let (start, end) = self.builder.value_full_span(val).unwrap_or((0, 0));
        self.builder.record_place_event(
            crate::ir::function::PlaceEventKind::Write {
                slot,
                projections: Vec::new(),
            },
            start,
            end,
        );
    }

    /// `bind`, which binds variables that the code after it lends as in `lent`.
    fn lending<T>(&mut self, lent: MutBorrows, bind: impl FnOnce(&mut Self) -> T) -> T {
        let outside = std::mem::replace(&mut self.mut_borrowed_vars, lent);
        let done = bind(self);
        self.mut_borrowed_vars = outside;
        done
    }

    /// Binds a loop's variable, or in a nested body one of the function
    /// around it: `val` is an element or a value that something else keeps,
    /// and the body has its own copy of it to change.
    fn bind_copy(&mut self, name: &str, val: ValueId, ty: IrType) {
        let is_mut_ref = matches!(ty, IrType::MutRef(_));
        if self.mut_borrowed_vars.needs_cell(name, is_mut_ref) {
            self.bind_scope_var(name, val, ty);
        } else if name != "_" {
            self.hide_variable(name);
            self.scope.insert(name.to_string(), (val, ty));
        }
    }

    /// Remembers the variable `name` before an inner binding takes the name,
    /// so that the scope of that binding can give it back. A `val g` in a
    /// block, a loop or a branch replaced an outer `g` for good (#219).
    fn hide_variable(&mut self, name: &str) {
        if let Some(var) = self.scope.get(name).cloned() {
            self.hidden.push(Hidden {
                name: name.to_string(),
                var: Some(var),
                slot: self.scope_slots.remove(name),
                cell: self.cell_vars.remove(name),
            });
        }
    }

    /// Gives back the variables hidden since `depth`.
    fn unhide_variables(&mut self, depth: usize) {
        while self.hidden.len() > depth {
            let Some(was) = self.hidden.pop() else {
                return;
            };
            match was.slot {
                Some(slot) => self.scope_slots.insert(was.name.clone(), slot),
                None => self.scope_slots.remove(&was.name),
            };
            match was.cell {
                Some(cell) => self.cell_vars.insert(was.name.clone(), cell),
                None => self.cell_vars.remove(&was.name),
            };
            match was.var {
                Some(var) => self.scope.insert(was.name, var),
                None => self.scope.remove(&was.name),
            };
        }
    }

    /// The value of the variable that `name` was when `hidden` was `depth`
    /// long, whatever has taken the name since.
    fn variable_at(&self, name: &str, depth: usize) -> Option<ValueId> {
        self.hidden[depth.min(self.hidden.len())..]
            .iter()
            .find(|h| h.name == name)
            .and_then(|h| h.var.as_ref())
            .or_else(|| self.scope.get(name))
            .map(|(val, _)| *val)
    }

    /// Lowers `body` in a scope of its own: what it binds is dropped and
    /// forgotten where it ends, unless it is the value `body` gives.
    fn in_scope<T>(
        &mut self,
        kept: impl Fn(&T) -> Option<ValueId>,
        body: impl FnOnce(&mut Self) -> Result<T, LowerError>,
    ) -> Result<T, LowerError> {
        self.enter_drop_scope();
        let result = body(self)?;
        if self.builder.is_current_block_terminated() {
            self.exit_drop_scope();
        } else {
            self.exit_drop_scope_with_drops(kept(&result).as_slice())?;
        }
        Ok(result)
    }

    /// `when p.name { .. }` for `p: &P`: what is matched belongs to `p`.
    fn mark_shared_scrutinee(&mut self, root: Option<&str>, val: ValueId) {
        if let Some(root) = root {
            if !self.in_stdlib && self.is_shared_ref_binding(root) {
                self.builder.mark_shared_ref(val, root);
            }
        }
    }

    /// E0507 for the value `val` of a branch when it is part of what is
    /// borrowed with `&`: `when m { M.T(s) => s }` for `m: &M` gives the
    /// payload away (#177). `root` names the place the branch ends with.
    fn check_branch_gives(
        &self,
        root: Option<&str>,
        val: ValueId,
        ty: &IrType,
        span: Span,
    ) -> Result<(), LowerError> {
        let Some(root) = root else {
            return Ok(());
        };
        if self.in_stdlib || !self.strict_ownership_active() || !self.is_move_type(ty) {
            return Ok(());
        }
        if self.builder.shared_ref_name(val).is_some() || self.is_shared_ref_binding(root) {
            return Err(Self::shared_borrow_move_error(root, ty, span));
        }
        Ok(())
    }

    /// Bind `name` to a part of the value `of` that a pattern takes out. A part
    /// of what is borrowed with `&` is borrowed too: `when m { M.T(s) => s }`
    /// for `m: &M` moved the payload out of the caller's value (#177).
    fn bind_payload(&mut self, of: ValueId, name: impl Into<String>, val: ValueId, ty: IrType) {
        let name = name.into();
        let shared = self.builder.shared_ref_name(of).is_some() && self.is_move_type(&ty);
        self.bind_scope_var(name.clone(), val, ty.clone());
        if shared {
            self.record_shared_binding(&name, val);
        }
    }

    /// Reads the current runtime `(ValueId, IrType)` for an in-scope variable,
    /// emitting `CellLoad` when the variable is backed by a mutable cell.
    /// Copies back every `&mut place` lent since `mark` (see
    /// `thir_ref_writebacks`): the callee has returned, so the cell holds the
    /// place's new value. The copy is the assignment `place = value`, lowered
    /// as the program would write it (#193).
    fn flush_thir_ref_writebacks(&mut self, mark: usize, span: Span) -> Result<(), LowerError> {
        if self.thir_ref_writebacks.len() <= mark {
            return Ok(());
        }
        let pending: Vec<_> = self.thir_ref_writebacks.drain(mark..).collect();
        for (_, cell, ty, place, lendable) in pending {
            if lendable == Lendable::EffectfulIndex {
                return Err(Self::effectful_index_lend(place.span));
            }
            let loaded = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: loaded,
                    cell,
                    result_ty: ty.clone(),
                },
                Some(ty.clone()),
            );
            let tmp = format!("__lent_{}", loaded.0);
            self.scope.insert(tmp.clone(), (loaded, ty));
            let stmt = crate::thir::ThirStmt {
                kind: crate::thir::ThirStmtKind::Assign {
                    target: place.clone(),
                    op: None,
                    value: crate::thir::ThirExpr {
                        kind: crate::thir::ThirExprKind::Value {
                            name: tmp.clone(),
                            resolution: crate::hir::Resolution::Local,
                        },
                        ty: place.ty.clone(),
                        span,
                    },
                },
                span,
            };
            let lowered = self.lower_thir_stmt(&stmt);
            self.scope.remove(&tmp);
            if let Some(Err(e)) = lowered {
                return Err(e);
            }
        }
        Ok(())
    }

    /// AST counterpart of `flush_thir_ref_writebacks`.
    fn flush_ast_ref_writebacks(&mut self, mark: usize, span: Span) -> Result<(), LowerError> {
        if self.ast_ref_writebacks.len() <= mark {
            return Ok(());
        }
        let pending: Vec<_> = self.ast_ref_writebacks.drain(mark..).collect();
        for (_, cell, ty, place, lendable) in pending {
            if lendable == Lendable::EffectfulIndex {
                return Err(Self::effectful_index_lend(place.span()));
            }
            let loaded = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: loaded,
                    cell,
                    result_ty: ty.clone(),
                },
                Some(ty.clone()),
            );
            let tmp = format!("__lent_{}", loaded.0);
            self.scope.insert(tmp.clone(), (loaded, ty));
            let stmt = AstStmt::Assign {
                target: Box::new(place),
                op: None,
                value: Box::new(AstExpr::Ident(crate::parser::ast::Ident {
                    name: tmp.clone(),
                    span,
                })),
                span,
            };
            let lowered = self.lower_stmt(&stmt);
            self.scope.remove(&tmp);
            lowered?;
        }
        Ok(())
    }

    /// Whether `&mut` of `name`, or of a part of it if `projected`, is lent in
    /// a cell and copied back: a part of a local (a whole one is in a cell of
    /// its own), and program state, whole or in part.
    fn lends_back(&self, name: &str, projected: bool) -> bool {
        if self.names_local(name) {
            projected
        } else {
            self.module.state_slot(name).is_some()
        }
    }

    /// Whether `e` is a part of a local variable or parameter, or program
    /// state, that `&mut` can lend and copy back: a field, tuple element or
    /// element at any depth (`p.f`, `self.a.b`, `t.0`, `xs[i]`, `rows[i].n`).
    /// An index is evaluated again for the copy, so it must not have effects
    /// (#193).
    fn thir_lendable_place(&self, e: &crate::thir::ThirExpr) -> Lendable {
        let mut cur = e;
        let mut projected = false;
        let mut pure = true;
        loop {
            match &cur.kind {
                crate::thir::ThirExprKind::Field { base, .. }
                | crate::thir::ThirExprKind::TupleIndex { base, .. } => cur = base,
                crate::thir::ThirExprKind::Index { base, indices } => {
                    pure &= indices.iter().all(thir_effect_free);
                    cur = base;
                }
                // `(*p).f`, a part of what `p` refers to.
                crate::thir::ThirExprKind::Deref(inner) if projected => cur = inner,
                _ => break,
            }
            projected = true;
        }
        match &cur.kind {
            crate::thir::ThirExprKind::Value { name, .. } if self.lends_back(name, projected) => {
                if pure {
                    Lendable::Place
                } else {
                    Lendable::EffectfulIndex
                }
            }
            _ => Lendable::No,
        }
    }

    /// AST counterpart of `thir_lendable_place`.
    fn ast_lendable_place(&self, e: &AstExpr) -> Lendable {
        let mut cur = e;
        let mut projected = false;
        let mut pure = true;
        loop {
            match cur {
                AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => cur = base,
                AstExpr::Index { base, indices, .. } => {
                    pure &= indices.iter().all(ast_effect_free);
                    cur = base;
                }
                AstExpr::Deref { expr, .. } if projected => cur = expr,
                _ => break,
            }
            projected = true;
        }
        match cur {
            AstExpr::Ident(id) if self.lends_back(&id.name, projected) => {
                if pure {
                    Lendable::Place
                } else {
                    Lendable::EffectfulIndex
                }
            }
            _ => Lendable::No,
        }
    }

    /// E0128: `return &mut h.n` would give a reference to a copy of the field.
    /// A call's argument is copied back (#193), and `val r = &mut h.n` is
    /// another name for the field (`compiler::kept_parts`). `whole` is for a
    /// variable at the top level of a file, which has no cell either.
    fn unlent_part_ref(span: Span, whole: bool) -> LowerError {
        if whole {
            return LowerError::rich(
                "E0128",
                crate::diagnostics::Diagnostic::error(
                    "`&mut` of a variable at the top level of a file can only be passed to a call"
                        .to_string(),
                )
                .with_primary_span(span.start.0, span.end.0, Some("this one is kept".into()))
                .with_help("use the variable itself: every function of the file can change it"),
            );
        }
        LowerError::rich(
            "E0128",
            crate::diagnostics::Diagnostic::error(
                "`&mut` of a field or element can only be kept in a `val` or passed to a call"
                    .to_string(),
            )
            .with_primary_span(span.start.0, span.end.0, Some("this one would go further".into()))
            .with_help("change it in place (`h.n += 1`), or pass `&mut h.n` to the function that changes it"),
        )
    }

    /// E0128: `&mut xs[f()]` would run `f` again to copy the element back.
    fn effectful_index_lend(span: Span) -> LowerError {
        LowerError::rich(
            "E0128",
            crate::diagnostics::Diagnostic::error(
                "cannot lend this element with `&mut`: its index has effects, and copying the element back would run them again".to_string(),
            )
            .with_primary_span(span.start.0, span.end.0, Some("index computed here".into()))
            .with_help("compute the index first, `val i = ...`, then lend `&mut xs[i]`"),
        )
    }

    /// `e`, a place about to be read and then written, with every index that
    /// has effects computed now and named: `xs[next()].n = 9` and
    /// `f(&mut xs[next()])` evaluate the place more than once. The names last
    /// for the statement (`unpin_indices`).
    fn pin_indices_thir(
        &mut self,
        e: &crate::thir::ThirExpr,
    ) -> Result<crate::thir::ThirExpr, LowerError> {
        use crate::thir::ThirExprKind as K;
        let mut out = e.clone();
        match &mut out.kind {
            K::Field { base, .. } | K::TupleIndex { base, .. } => {
                **base = self.pin_indices_thir(base)?;
            }
            K::Index { base, indices } => {
                **base = self.pin_indices_thir(base)?;
                for index in indices {
                    if thir_effect_free(index) {
                        continue;
                    }
                    let (v, t) = self.lower_thir_expr_req(index)?;
                    index.kind = K::Value {
                        name: self.pin_index(v, t),
                        resolution: crate::hir::Resolution::Local,
                    };
                }
            }
            _ => {}
        }
        Ok(out)
    }

    /// AST counterpart of `pin_indices_thir`.
    fn pin_indices_ast(&mut self, e: &AstExpr) -> Result<AstExpr, LowerError> {
        let mut out = e.clone();
        match &mut out {
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
                **base = self.pin_indices_ast(base)?;
            }
            AstExpr::Index { base, indices, .. } => {
                **base = self.pin_indices_ast(base)?;
                for index in indices {
                    if ast_effect_free(index) {
                        continue;
                    }
                    let (v, t) = self.lower_expr(index)?;
                    *index = AstExpr::Ident(crate::parser::ast::Ident {
                        name: self.pin_index(v, t),
                        span: index.span(),
                    });
                }
            }
            _ => {}
        }
        Ok(out)
    }

    fn pin_index(&mut self, value: ValueId, ty: IrType) -> String {
        let name = format!("__index_{}", value.0);
        self.scope.insert(name.clone(), (value, ty));
        self.pinned_indices.push(name.clone());
        name
    }

    fn unpin_indices(&mut self, mark: usize) {
        for name in self.pinned_indices.drain(mark..).collect::<Vec<_>>() {
            self.scope.remove(&name);
        }
    }

    /// AST counterpart of `lend_receiver_mut_thir` (#194).
    fn lend_receiver_mut_ast(
        &mut self,
        base: &AstExpr,
        base_val: ValueId,
        base_ty: &IrType,
    ) -> Result<ValueId, LowerError> {
        if matches!(base_ty, IrType::MutRef(_)) {
            return Ok(base_val);
        }
        let mut root = base;
        while let AstExpr::FieldAccess { base: inner, .. }
        | AstExpr::TupleIndex { base: inner, .. }
        | AstExpr::Index { base: inner, .. } = root
        {
            root = inner;
        }
        if matches!(root, AstExpr::Ident(_)) {
            let lent = AstExpr::RefMut {
                expr: Box::new(base.clone()),
                span: base.span(),
            };
            return self.lower_expr_keep_ref(&lent).map(|(v, _)| v);
        }
        let cell = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::CellNew {
                result: cell,
                init: base_val,
                elem_ty: base_ty.clone(),
            },
            Some(IrType::MutRef(Box::new(base_ty.clone()))),
        );
        Ok(cell)
    }

    /// Whether `name` is a local variable (a scope value or a cell), as
    /// opposed to a type, module or global reached by a path.
    fn names_local(&self, name: &str) -> bool {
        let resolved = self.resolve_unqualified_name(name);
        self.cell_vars.contains_key(&resolved) || self.scope.contains_key(&resolved)
    }

    fn load_scope_var(&mut self, name: &str) -> Option<(ValueId, IrType)> {
        if let Some((cell, elem_ty)) = self.cell_vars.get(name).cloned() {
            let loaded = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: loaded,
                    cell,
                    result_ty: elem_ty.clone(),
                },
                Some(elem_ty.clone()),
            );
            if let Some(&slot) = self.scope_slots.get(name) {
                self.builder.map_value_slot_if_unset(loaded, slot);
            }
            return Some((loaded, elem_ty));
        }
        self.scope.get(name).cloned()
    }

    /// Unwraps one layer of `IrType::MutRef` via `CellLoad` for value contexts.
    fn auto_deref_if_mut_ref(
        &mut self,
        val: ValueId,
        ty: IrType,
        span: crate::parser::lexer::Span,
    ) -> (ValueId, IrType) {
        if let IrType::MutRef(inner) = ty {
            // Read as a value, the reference lends nothing to copy back.
            self.thir_ref_writebacks.retain(|(lent, ..)| *lent != val);
            self.ast_ref_writebacks.retain(|(lent, ..)| *lent != val);
            let loaded = self.builder.fresh_value();
            let inner_ty = *inner;
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: loaded,
                    cell: val,
                    result_ty: inner_ty.clone(),
                },
                Some(inner_ty.clone()),
            );
            self.builder.note_value_span(loaded, span.start.0);
            (loaded, inner_ty)
        } else {
            (val, ty)
        }
    }

    /// The value in the reference `val`, for a payload that is read from it.
    fn held_in_ref(
        &mut self,
        val: ValueId,
        ty: IrType,
        index: usize,
        span: Span,
    ) -> (ValueId, IrType) {
        match crate::parser::ast::payload_of(index) {
            Some(_) => self.auto_deref_if_mut_ref(val, ty, span),
            None => (val, ty),
        }
    }

    /// A `&mut [T; N]` given to a `&mut [T]` parameter: the array in the cell.
    /// Unlike a read of the reference (`auto_deref_if_mut_ref`), this lends
    /// it, so a field or an element lent this way is still copied back.
    fn lend_as_slice(&mut self, val: ValueId, ty: IrType) -> (ValueId, IrType) {
        let IrType::MutRef(inner) = ty else {
            return (val, ty);
        };
        let loaded = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::CellLoad {
                result: loaded,
                cell: val,
                result_ty: (*inner).clone(),
            },
            Some((*inner).clone()),
        );
        (loaded, *inner)
    }

    fn lower_expr_for_expected_ty(
        &mut self,
        expr: &AstExpr,
        expected_ty: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let Some(expected @ IrType::MutRef(_)) = expected_ty {
            let arg = self.wanting(expected_ty, |this| this.lower_expr_keep_ref(expr))?;
            Self::check_mut_argument(&arg.1, expected, expr.span())?;
            Ok(arg)
        } else if matches!(expected_ty, Some(IrType::Slice { is_mut: true, .. })) {
            let (v, t) = self.wanting(expected_ty, |this| this.lower_expr_keep_ref(expr))?;
            Ok(self.lend_as_slice(v, t))
        } else {
            let (v, t) = self.wanting(expected_ty, |this| this.lower_expr(expr))?;
            self.coerce_to_elem(expected_ty, v, t, expr.span())
        }
    }

    /// Whether `&mut x`, for an `x` that holds a reference of the type `held`,
    /// passes that reference on, as `bump(&mut x)` does for an `x: &mut i64`.
    /// Only where one reference is asked for: `&mut x` is a `&mut &mut i64`
    /// otherwise.
    fn lends_on(&self, held: &IrType) -> bool {
        is_reference(held)
            && match self.wanted() {
                Some(IrType::MutRef(inner)) => !is_reference(inner),
                Some(IrType::Slice { is_mut, .. }) => *is_mut,
                _ => false,
            }
    }

    /// What `&mut x` should give where a generic function takes a `&mut T`:
    /// one reference, to a type not known yet.
    fn loan_for(param: Option<&crate::parser::ast::AstParam>) -> Option<IrType> {
        use crate::parser::ast::AstType;
        match param.map(|p| &p.ty) {
            Some(AstType::RefMut(to, _)) if !matches!(**to, AstType::RefMut(..)) => {
                Some(IrType::MutRef(Box::new(IrType::Infer)))
            }
            _ => None,
        }
    }

    fn check_mut_argument(
        actual: &IrType,
        expected: &IrType,
        span: Span,
    ) -> Result<(), LowerError> {
        // A mutable argument uses the cell ABI. Passing the payload directly
        // would let the callee interpret arbitrary data as a cell pointer.
        if actual != expected {
            return Err(LowerError::rich(
                "E0101",
                crate::diagnostics::Diagnostic::error(format!(
                    "expected `{}`, found `{}`",
                    hints::type_name(expected),
                    hints::type_name(actual)
                ))
                .with_primary_span(
                    span.start.0,
                    span.end.0,
                    Some("mutable reference required here".into()),
                )
                .with_help(
                    "pass a matching mutable reference or borrow an owned value with `&mut`"
                        .to_string(),
                ),
            ));
        }
        Ok(())
    }

    fn lower_thir_expr_for_expected_ty(
        &mut self,
        expr: &crate::thir::ThirExpr,
        expected_ty: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let Some(expected @ IrType::MutRef(_)) = expected_ty {
            let arg = self.wanting(expected_ty, |this| this.lower_thir_expr_keep_ref_req(expr))?;
            Self::check_mut_argument(&arg.1, expected, expr.span)?;
            Ok(arg)
        } else if matches!(expected_ty, Some(IrType::Slice { is_mut: true, .. })) {
            let (v, t) =
                self.wanting(expected_ty, |this| this.lower_thir_expr_keep_ref_req(expr))?;
            Ok(self.lend_as_slice(v, t))
        } else {
            let (v, t) = self.wanting(expected_ty, |this| this.lower_thir_expr_req(expr))?;
            self.coerce_to_elem(expected_ty, v, t, expr.span)
        }
    }

    /// Coerces an AST/THIR conditional or match branch result `(val, ty)` when
    /// other branches return `target_ty`, emitting `CellLoad` for `MutRef(target_ty)`.
    fn coerce_branch_mut_ref(
        &mut self,
        val: ValueId,
        ty: IrType,
        target_ty: &IrType,
        span: crate::parser::lexer::Span,
    ) -> (ValueId, IrType) {
        if matches!(ty, IrType::MutRef(_)) && !matches!(target_ty, IrType::MutRef(_)) {
            self.auto_deref_if_mut_ref(val, ty, span)
        } else {
            (val, ty)
        }
    }

    pub(super) fn deref_assign_error(ptr_ty: &IrType, span: Span) -> LowerError {
        let msg =
            format!("cannot assign through `*expr` of type `{ptr_ty}`: target must be `&mut T`");
        LowerError::rich(
            "E0128",
            crate::diagnostics::Diagnostic::error(msg).with_primary_span(
                span.start.0,
                span.end.0,
                None,
            ),
        )
    }

    pub(super) fn lower_deref_assign(
        &mut self,
        ptr_expr: &AstExpr,
        op: Option<BinOp>,
        value: &AstExpr,
        span: Span,
    ) -> Result<(), LowerError> {
        let (ptr_val, ptr_ty) = self.lower_expr_keep_ref(ptr_expr)?;
        let IrType::MutRef(inner_box) = ptr_ty else {
            return Err(Self::deref_assign_error(&ptr_ty, span));
        };
        let elem_ty = *inner_box;
        let new_val = if let Some(bin_op) = op {
            let cur_val = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::CellLoad {
                    result: cur_val,
                    cell: ptr_val,
                    result_ty: elem_ty.clone(),
                },
                Some(elem_ty.clone()),
            );
            self.builder.note_value_span(cur_val, span.start.0);
            let (rhs_val, _) = self.lower_expr(value)?;
            self.compound(bin_op, cur_val, &elem_ty, rhs_val)
        } else {
            let (val, val_ty) = self.lower_assigned(value, Some(&elem_ty))?;
            if !assignable(&val_ty, &elem_ty) {
                return Err(LowerError::TypeMismatch {
                    expected: hints::type_name(&elem_ty),
                    found: hints::type_name(&val_ty),
                    span,
                });
            }
            val
        };
        self.builder.push_instr(
            IrInstr::CellStore {
                cell: ptr_val,
                value: new_val,
            },
            None,
        );
        Ok(())
    }

    /// Records a read of `name` at `span` for IR-level NLL borrow checking.
    fn record_read_place(&mut self, name: &str, span: Span) {
        let resolved = self.resolve_unqualified_name(name);
        if let Some(&slot) = self.scope_slots.get(&resolved) {
            if let Some(&(val, _)) = self.scope.get(&resolved) {
                self.builder
                    .note_value_full_span(val, span.start.0, span.end.0);
            }
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Read {
                    slot,
                    projections: Vec::new(),
                },
                span.start.0,
                span.end.0,
            );
        }
    }

    /// Whether the record a field assignment rebuilds can be read field by
    /// field: `root` is a plain local (not program state, a captured cell or
    /// a `&mut` binding) and the place `root.a.b` is a record.
    fn field_assign_base_is_local(&self, root: &str, place_ty: &IrType) -> bool {
        let resolved = self.resolve_unqualified_name(root);
        self.scope_slots.contains_key(&resolved)
            && !self.cell_vars.contains_key(&resolved)
            && matches!(place_ty, IrType::Struct { .. })
    }

    /// Loads the record that `base.f = v` rebuilds when `base` is a local
    /// record or a field path into one (`s`, `s.a.b`), without recording a
    /// read of all of it. The assignment copies only the other fields, and
    /// `record_read_fields` records reads of exactly those, so
    /// `s.f = step(s.f)` after `s.f` was moved out is not a use of the moved
    /// field. `None` for any other base.
    pub(crate) fn load_thir_field_assign_base(
        &mut self,
        base: &crate::thir::ThirExpr,
    ) -> Option<Result<FieldAssignBase, LowerError>> {
        let root = Self::thir_place_root_name(base)?;
        let (_, _, place_ty) = self.resolve_thir_place_slot_only(base)?;
        if !self.field_assign_base_is_local(root, &place_ty) {
            return None;
        }
        match self.resolve_thir_place(base)? {
            Ok((val, ty, Some(place))) if matches!(ty, IrType::Struct { .. }) => {
                Some(Ok((val, ty, place)))
            }
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// AST counterpart of `load_thir_field_assign_base`.
    pub(crate) fn load_ast_field_assign_base(
        &mut self,
        base: &AstExpr,
    ) -> Option<Result<FieldAssignBase, LowerError>> {
        let root = Self::ast_place_root_name(base)?;
        let (_, _, place_ty) = self.resolve_ast_place_slot_only(base)?;
        if !self.field_assign_base_is_local(root, &place_ty) {
            return None;
        }
        match self.resolve_ast_place(base) {
            Ok((val, ty, Some(place))) if matches!(ty, IrType::Struct { .. }) => {
                Some(Ok((val, ty, place)))
            }
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// Record the assignment to part `index` of the local place `base` as a
    /// write of exactly that part. The assignment rebuilds every record
    /// around the part, up to the variable; until `end_part_write`, those
    /// steps record nothing (#179). Gives whether this call began it.
    pub(crate) fn begin_part_write(
        &mut self,
        root: Option<&str>,
        base: Option<(crate::ir::function::PlaceSlot, Vec<usize>, IrType)>,
        index: usize,
        span: Span,
    ) -> bool {
        let (Some(root), Some((slot, mut path, _))) = (root, base) else {
            return false;
        };
        let resolved = self.resolve_unqualified_name(root);
        if self.part_write_recorded
            || self.cell_vars.contains_key(&resolved)
            || !self.scope_slots.contains_key(&resolved)
            || matches!(self.scope.get(&resolved), Some((_, IrType::MutRef(_))))
        {
            return false;
        }
        path.push(index);
        self.builder.record_place_event(
            crate::ir::function::PlaceEventKind::Write {
                slot,
                projections: path,
            },
            span.start.0,
            span.end.0,
        );
        self.part_write_recorded = true;
        true
    }

    /// Records reads of fields `fields` of the place `(slot, projections)`.
    pub(crate) fn record_read_fields(
        &mut self,
        place: &(crate::ir::function::PlaceSlot, Vec<usize>),
        fields: &[usize],
        span: Span,
    ) {
        // The other fields are carried over, not used: after `val k =
        // o.inner.xs`, `o.inner.tag = "z"` leaves `xs` moved and is fine.
        if self.part_write_recorded {
            return;
        }
        let (slot, projections) = place;
        for &i in fields {
            let mut path = projections.clone();
            path.push(i);
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Read {
                    slot: *slot,
                    projections: path,
                },
                span.start.0,
                span.end.0,
            );
        }
    }

    /// Records a write/reassignment to `name` (optionally a field) at `span`.
    fn record_assign_place(
        &mut self,
        name: &str,
        field_index: Option<usize>,
        val: ValueId,
        span: Span,
    ) {
        let resolved = self.resolve_unqualified_name(name);
        let slot = self
            .scope_slots
            .get(&resolved)
            .copied()
            .unwrap_or_else(|| self.bind_place_slot(&resolved, val));
        self.builder.map_value_slot_if_unset(val, slot);
        if self.part_write_recorded {
            return;
        }
        self.builder.record_place_event(
            crate::ir::function::PlaceEventKind::Write {
                slot,
                projections: field_index.into_iter().collect(),
            },
            span.start.0,
            span.end.0,
        );
    }

    /// Emits `IrInstr::Borrow` and records `PlaceEventKind::Borrow` when borrowing a tracked place.
    fn emit_borrow_marker(
        &mut self,
        place_val: ValueId,
        ty: IrType,
        is_mut: bool,
        slot_proj: Option<(crate::ir::function::PlaceSlot, Vec<usize>)>,
        span: Span,
    ) -> (ValueId, IrType) {
        let slot = slot_proj.as_ref().map(|(slot, _)| *slot);
        if let Some((slot, projections)) = slot_proj {
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Borrow { slot, projections },
                span.start.0,
                span.end.0,
            );
        }
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Borrow {
                result,
                place: place_val,
                is_mut,
            },
            Some(ty.clone()),
        );
        if !is_mut && self.strict_ownership_active() {
            self.builder.mark_shared_borrow(result, slot);
        }
        (result, ty)
    }

    /// Emits `IrInstr::Move` and records `PlaceEventKind::Move` when moving a tracked place.
    ///
    /// `place` carries the binding slot and its field/tuple projection path, so
    /// moving `p.a` only invalidates `p.a` instead of the whole record.
    fn emit_move_marker(
        &mut self,
        place_val: ValueId,
        ty: IrType,
        place: Option<(crate::ir::function::PlaceSlot, Vec<usize>)>,
        span: Span,
    ) -> (ValueId, IrType) {
        if let Some((slot, projections)) = place {
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Move { slot, projections },
                span.start.0,
                span.end.0,
            );
        }
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Move {
                result,
                place: place_val,
            },
            Some(ty.clone()),
        );
        (result, ty)
    }

    fn strict_ownership_active(&self) -> bool {
        !self.in_stdlib
    }

    fn is_move_type(&self, ty: &IrType) -> bool {
        is_move_type_with_defs(
            ty,
            &self.module.enum_defs,
            &self.module.copy_structs,
            self.in_stdlib,
        )
    }

    fn is_callee_param_shared_ref(&self, callee: &str, slot: usize) -> bool {
        if CURRENT_SHARED_REF_PARAMS.with(|m| {
            m.borrow()
                .get(callee)
                .and_then(|v| v.get(slot))
                .copied()
                .unwrap_or(false)
        }) {
            return true;
        }
        if let Some(gf) = self.generic_fns.get(callee) {
            return gf
                .params
                .get(slot)
                .is_some_and(|p| is_shared_ref_ast_ty(&p.ty));
        }
        false
    }

    fn record_shared_binding(&mut self, name: &str, val: ValueId) {
        // Explicit &T grants read-only access even when implicit moves are off.
        if !self.in_stdlib {
            self.builder.mark_shared_ref(val, name);
            if let Some(&(cell, _)) = self.cell_vars.get(name) {
                self.builder.mark_shared_ref(cell, name);
            }
        }
    }

    // Synchronization handles may be shared, ordinary non-Copy values need
    // an ownership transfer (spawn) or read-only capture (parallel loop).
    fn worker_needs_exclusive_owner(&self, ty: &IrType) -> bool {
        // Repeated awaits on one scheduler are valid. A task handle is
        // scheduler-local and cannot be shared with another worker.
        self.strict_ownership_active() && (self.is_move_type(ty) || matches!(ty, IrType::Task(_)))
    }

    // Moving a task handle does not move its scheduler. Inspect stored
    // payloads, including recursive records, but not function signatures.
    fn holds_local_task(ty: &IrType) -> bool {
        use IrType as T;
        match ty {
            T::Task(_) => true,
            T::Struct { fields, .. } => fields.walk().any(|(_, t)| Self::holds_local_task(t)),
            T::Tuple(ts) | T::HktApp { args: ts, .. } => ts.iter().any(Self::holds_local_task),
            T::ResultType(a, b) | T::Map(a, b) => {
                Self::holds_local_task(a) || Self::holds_local_task(b)
            }
            T::List(t)
            | T::Option(t)
            | T::Array { elem: t, .. }
            | T::Slice { elem: t, .. }
            | T::Chan(t)
            | T::Mutex(t)
            | T::Atomic(t)
            | T::WeakRef(t)
            | T::MutRef(t) => Self::holds_local_task(t),
            _ => false,
        }
    }

    // Inspect the lifted body after lowering so shadowed and unused locals
    // do not keep loans alive. Preserve the leading loop induction argument.
    fn prepare_worker_captures(
        worker: &mut crate::ir::function::IrFunction,
        captures: &mut Vec<(String, ValueId, IrType)>,
        prefix: usize,
        span: Span,
    ) -> Result<(), LowerError> {
        let used: HashSet<_> = worker
            .blocks
            .iter()
            .flat_map(|block| block.all_operands())
            .collect();
        let entry = &mut worker.blocks[0];
        debug_assert_eq!(entry.params.len(), captures.len() + prefix);
        let removed: HashSet<_> = entry
            .params
            .iter()
            .skip(prefix)
            .map(|param| param.id)
            .filter(|id| !used.contains(id))
            .collect();
        let mut params = entry.params.iter().skip(prefix);
        captures.retain(|_| !removed.contains(&params.next().unwrap().id));
        let mut params = entry.params.iter();
        worker
            .params
            .retain(|_| !removed.contains(&params.next().unwrap().id));
        entry.params.retain(|param| !removed.contains(&param.id));
        worker.value_defs.retain(|id, _| !removed.contains(id));
        worker.value_types.retain(|id, _| !removed.contains(id));
        worker
            .place_meta
            .shared_refs
            .retain(|id, _| !removed.contains(id));
        for (name, _, ty) in captures {
            if Self::holds_local_task(ty) {
                return Err(LowerError::rich(
                    "E0373",
                    crate::diagnostics::Diagnostic::error(format!(
                        "worker cannot capture thread-local task in `{name}`"
                    ))
                    .with_primary_span(
                        span.start.0,
                        span.end.0,
                        Some("the task belongs to its creating thread".into()),
                    )
                    .with_help(
                        "create the task inside the worker or send its result over a channel"
                            .to_string(),
                    ),
                ));
            }
        }
        Ok(())
    }

    // Run after unused captures are removed. A worker may outlive the caller,
    // so it must own its ordinary heap payloads. Synchronization handles share
    // their storage by design.
    fn spawn_arguments(
        &mut self,
        captures: Vec<(String, ValueId, IrType)>,
        span: Span,
    ) -> Result<Vec<ValueId>, LowerError> {
        captures
            .into_iter()
            .map(|(name, val, ty)| {
                if matches!(ty, IrType::MutRef(_) | IrType::Slice { .. })
                    || (self.strict_ownership_active() && self.is_shared_ref_binding(&name))
                {
                    return Err(LowerError::rich(
                        "E0373",
                        crate::diagnostics::Diagnostic::error(format!(
                            "spawned worker cannot capture borrowed value `{name}`"
                        ))
                        .with_primary_span(
                            span.start.0,
                            span.end.0,
                            Some("borrow escapes into this worker".into()),
                        )
                        .with_help(
                            "create an owned copy before spawning or communicate through a channel"
                                .to_string(),
                        ),
                    ));
                }
                if self.worker_needs_exclusive_owner(&ty) {
                    let place = self.scope_slots.get(&name).map(|slot| (*slot, Vec::new()));
                    return Ok(self.emit_move_marker(val, ty, place, span).0);
                }
                Ok(val)
            })
            .collect()
    }

    fn is_shared_ref_binding(&self, name: &str) -> bool {
        let resolved = self.resolve_unqualified_name(name);
        self.scope
            .get(&resolved)
            .is_some_and(|(id, _)| self.builder.shared_ref_name(*id).is_some())
    }

    /// Whether `root` is a name the parser gave a nested pattern.
    fn is_payload_name(root: Option<&str>) -> bool {
        root.is_some_and(|n| n.starts_with(crate::parser::PAYLOAD_PREFIX))
    }

    fn ast_place_root_name(expr: &AstExpr) -> Option<&str> {
        match expr {
            AstExpr::Ident(id) => Some(&id.name),
            AstExpr::FieldAccess { base, .. } | AstExpr::TupleIndex { base, .. } => {
                Self::ast_place_root_name(base)
            }
            _ => None,
        }
    }

    fn thir_place_root_name(expr: &crate::thir::ThirExpr) -> Option<&str> {
        match &expr.kind {
            crate::thir::ThirExprKind::Value { name, .. } => Some(name.as_str()),
            crate::thir::ThirExprKind::Field { base, .. }
            | crate::thir::ThirExprKind::TupleIndex { base, .. } => {
                Self::thir_place_root_name(base)
            }
            _ => None,
        }
    }

    fn resolve_ast_place_slot_only(
        &self,
        expr: &AstExpr,
    ) -> Option<(crate::ir::function::PlaceSlot, Vec<usize>, IrType)> {
        match expr {
            AstExpr::Ident(id) => {
                let resolved = self.resolve_unqualified_name(&id.name);
                let slot = self.scope_slots.get(&resolved).copied()?;
                let ty = self
                    .cell_vars
                    .get(&resolved)
                    .map(|(_, t)| t.clone())
                    .or_else(|| self.scope.get(&resolved).map(|(_, t)| t.clone()))?;
                Some((slot, Vec::new(), ty))
            }
            AstExpr::FieldAccess { base, field, .. } => {
                let (slot, mut projs, base_ty) = self.resolve_ast_place_slot_only(base)?;
                let IrType::Struct { name, fields } = &base_ty else {
                    return None;
                };
                let resolved_fields = if !fields.is_empty() {
                    &fields[..]
                } else if let Some(f) = self.local_struct_defs.get(name) {
                    f.as_slice()
                } else {
                    self.module.struct_def(name)?.as_slice()
                };
                let (idx, (_, f_ty)) = resolved_fields
                    .iter()
                    .enumerate()
                    .find(|(_, (n, _))| n == field)?;
                projs.push(idx);
                Some((slot, projs, f_ty.clone()))
            }
            AstExpr::TupleIndex { base, index, .. } => {
                let (slot, mut projs, base_ty) = self.resolve_ast_place_slot_only(base)?;
                let IrType::Tuple(elems) = base_ty else {
                    return None;
                };
                let elem_ty = elems.get(*index)?.clone();
                projs.push(*index);
                Some((slot, projs, elem_ty))
            }
            _ => None,
        }
    }

    fn resolve_thir_place_slot_only(
        &self,
        expr: &crate::thir::ThirExpr,
    ) -> Option<(crate::ir::function::PlaceSlot, Vec<usize>, IrType)> {
        match &expr.kind {
            crate::thir::ThirExprKind::Value { name, .. } => {
                let resolved = self.resolve_unqualified_name(name);
                let slot = self.scope_slots.get(&resolved).copied()?;
                let ty = self
                    .cell_vars
                    .get(&resolved)
                    .map(|(_, t)| t.clone())
                    .or_else(|| self.scope.get(&resolved).map(|(_, t)| t.clone()))?;
                Some((slot, Vec::new(), ty))
            }
            crate::thir::ThirExprKind::Field { base, field, .. } => {
                let (slot, mut projs, base_ty) = self.resolve_thir_place_slot_only(base)?;
                let IrType::Struct { name, fields } = &base_ty else {
                    return None;
                };
                let resolved_fields = if !fields.is_empty() {
                    &fields[..]
                } else if let Some(f) = self.local_struct_defs.get(name) {
                    f.as_slice()
                } else {
                    self.module.struct_def(name)?.as_slice()
                };
                let (idx, (_, f_ty)) = resolved_fields
                    .iter()
                    .enumerate()
                    .find(|(_, (n, _))| n == field)?;
                projs.push(idx);
                Some((slot, projs, f_ty.clone()))
            }
            crate::thir::ThirExprKind::TupleIndex { base, index } => {
                let (slot, mut projs, base_ty) = self.resolve_thir_place_slot_only(base)?;
                let IrType::Tuple(elems) = base_ty else {
                    return None;
                };
                let elem_ty = elems.get(*index)?.clone();
                projs.push(*index);
                Some((slot, projs, elem_ty))
            }
            _ => None,
        }
    }

    fn shared_borrow_move_error(root: &str, ty: &IrType, span: Span) -> LowerError {
        LowerError::rich(
            "E0507",
            crate::diagnostics::Diagnostic::error(format!(
                "cannot move `{}` (type `{}`) out of shared borrow `&{}`",
                root, ty, root
            ))
            .with_primary_span(span.start.0, span.end.0, Some("move out of `&` borrow here".into()))
            .with_help(format!(
                "call `.clone()` on `{root}` to create an owned copy, or pass `&{root}` if the consumer only reads it"
            )),
        )
    }

    /// An array of values that are copied: `var b = a` gives `b` an array of
    /// its own (known-issues #212). An array of `str` or records is moved.
    fn is_value_array(&self, ty: &IrType) -> bool {
        matches!(ty, IrType::Array { .. })
            && ty.is_copy_type_with_defs(
                Some(&self.module.enum_defs),
                Some(&self.module.copy_structs),
            )
    }

    /// `val`, a fixed array about to get another owner (a variable, a field,
    /// a reference to a part of a value), with storage of its own.
    /// `made_here` when nothing else has it: an array literal.
    fn own_array(&mut self, val: ValueId, ty: &IrType, made_here: bool) -> ValueId {
        if made_here || !self.is_value_array(ty) {
            return val;
        }
        self.copy_array(val, ty)
    }

    /// `val`, an array that is about to be written to, read out of a value
    /// that a closure may hold as well.
    fn part_array(&mut self, val: ValueId, ty: &IrType) -> ValueId {
        if Self::read_copies(ty) || !matches!(ty, IrType::Array { .. }) {
            return val;
        }
        self.copy_array(val, ty)
    }

    /// `val`, about to be captured by a closure. The variable's array is
    /// written to in place, so the closure needs one of its own.
    fn captured_array(&mut self, val: ValueId, ty: &IrType) -> ValueId {
        if self.is_value_array(ty) {
            return val;
        }
        self.part_array(val, ty)
    }

    fn copy_array(&mut self, val: ValueId, ty: &IrType) -> ValueId {
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ArrayCopy {
                result,
                array: val,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        result
    }

    /// Whether lowering an expression that is read out of a value (`c.a`,
    /// `rows[i]`) gives a new array by itself: one of scalars is copied when
    /// it is read, one of arrays is shared with where it was.
    fn read_copies(ty: &IrType) -> bool {
        matches!(ty, IrType::Array { elem, .. } if matches!(**elem, IrType::Scalar(_)))
    }

    fn thir_makes_array(e: &crate::thir::ThirExpr, ty: &IrType) -> bool {
        match &e.kind {
            crate::thir::ThirExprKind::Array(_) => true,
            crate::thir::ThirExprKind::Index { .. }
            | crate::thir::ThirExprKind::Field { .. }
            | crate::thir::ThirExprKind::TupleIndex { .. } => Self::read_copies(ty),
            _ => false,
        }
    }

    fn ast_makes_array(e: &AstExpr, ty: &IrType) -> bool {
        match e {
            AstExpr::ArrayLit { .. } => true,
            AstExpr::Index { .. } | AstExpr::FieldAccess { .. } | AstExpr::TupleIndex { .. } => {
                Self::read_copies(ty)
            }
            _ => false,
        }
    }

    /// The last step of `a[i] = v`: `value`, the changed array, stored in the
    /// variable it was read from. A `&mut` parameter, a variable kept in a
    /// cell and a state variable are read by loading a copy of the array
    /// (the interpreter's loads always copy), so the change stopped there.
    fn store_array_root(&mut self, name: &str, value: ValueId) {
        let resolved = self.resolve_unqualified_name(name);
        let cell = match self.cell_vars.get(&resolved).cloned() {
            Some((cell, IrType::MutRef(inner))) => {
                let held = self.builder.fresh_value();
                let ty = IrType::MutRef(inner);
                self.builder.push_instr(
                    IrInstr::CellLoad {
                        result: held,
                        cell,
                        result_ty: ty.clone(),
                    },
                    Some(ty),
                );
                Some(held)
            }
            Some((cell, _)) => Some(cell),
            None => match self
                .scope
                .get(name)
                .or_else(|| self.scope.get(&resolved))
                .cloned()
            {
                Some((held, IrType::MutRef(_))) => Some(held),
                Some(_) => None,
                None => {
                    if self.module.state_slot(name).is_some() {
                        self.state_set(name, value);
                    }
                    None
                }
            },
        };
        if let Some(cell) = cell {
            self.builder
                .push_instr(IrInstr::CellStore { cell, value }, None);
        }
    }

    fn consume_owned_thir(
        &mut self,
        expr: &crate::thir::ThirExpr,
        val: ValueId,
        ty: IrType,
    ) -> Result<(ValueId, IrType), LowerError> {
        if !self.is_move_type(&ty) {
            return Ok((val, ty));
        }
        if let Some(name) = self.builder.shared_ref_name(val) {
            return Err(Self::shared_borrow_move_error(name, &ty, expr.span));
        }
        if let Some(root) = Self::thir_place_root_name(expr) {
            if self.is_shared_ref_binding(root) && self.strict_ownership_active() {
                return Err(Self::shared_borrow_move_error(root, &ty, expr.span));
            }
            if let Some((slot, projs, _)) = self.resolve_thir_place_slot_only(expr) {
                return Ok(self.emit_move_marker(val, ty, Some((slot, projs)), expr.span));
            }
        }
        Ok((val, ty))
    }

    fn consume_owned_ast(
        &mut self,
        expr: &AstExpr,
        val: ValueId,
        ty: IrType,
    ) -> Result<(ValueId, IrType), LowerError> {
        if !self.is_move_type(&ty) {
            return Ok((val, ty));
        }
        if let Some(name) = self.builder.shared_ref_name(val) {
            return Err(Self::shared_borrow_move_error(name, &ty, expr.span()));
        }
        if let Some(root) = Self::ast_place_root_name(expr) {
            if self.is_shared_ref_binding(root) && self.strict_ownership_active() {
                return Err(Self::shared_borrow_move_error(root, &ty, expr.span()));
            }
            if let Some((slot, projs, _)) = self.resolve_ast_place_slot_only(expr) {
                return Ok(self.emit_move_marker(val, ty, Some((slot, projs)), expr.span()));
            }
        }
        Ok((val, ty))
    }

    /// Resolves a THIR place expression without recording a `Read` on the root local.
    fn resolve_thir_place(
        &mut self,
        expr: &crate::thir::ThirExpr,
    ) -> Option<Result<ResolvedPlace, LowerError>> {
        match &expr.kind {
            crate::thir::ThirExprKind::Value { name, .. } => {
                let resolved = self.resolve_unqualified_name(name);
                if let Some((val, ty)) = self.load_scope_var(&resolved) {
                    let slot = self.scope_slots.get(&resolved).copied();
                    return Some(Ok((val, ty, slot.map(|s| (s, Vec::new())))));
                }
                self.try_lower_thir_expr(expr)
                    .map(|r| r.map(|(v, t)| (v, t, None)))
            }
            crate::thir::ThirExprKind::Field { base, field, .. } => {
                // `Kind.Variant` or `module.CONST`: the base names no local,
                // so the whole path is a value with no place (#191).
                if let crate::thir::ThirExprKind::Value { name, .. } = &base.kind {
                    if !self.names_local(name) {
                        return self
                            .try_lower_thir_expr(expr)
                            .map(|r| r.map(|(v, t)| (v, t, None)));
                    }
                }
                match self.resolve_thir_place(base) {
                    Some(Ok((base_val, base_ty, Some((slot, mut projs))))) => {
                        if let IrType::Struct { fields, .. } = &base_ty {
                            if let Some((idx, (_, f_ty))) =
                                fields.iter().enumerate().find(|(_, (n, _))| n == field)
                            {
                                let f_ty = f_ty.clone();
                                let res = self.builder.fresh_value();
                                self.builder.push_instr(
                                    IrInstr::GetField {
                                        result: res,
                                        base: base_val,
                                        field_index: idx,
                                        result_ty: f_ty.clone(),
                                    },
                                    Some(f_ty.clone()),
                                );
                                projs.push(idx);
                                return Some(Ok((res, f_ty, Some((slot, projs)))));
                            }
                        }
                        self.try_lower_thir_expr(expr)
                            .map(|r| r.map(|(v, t)| (v, t, None)))
                    }
                    Some(Ok((v, t, None))) => {
                        let _ = (v, t);
                        self.try_lower_thir_expr(expr)
                            .map(|r| r.map(|(v, t)| (v, t, None)))
                    }
                    Some(Err(e)) => Some(Err(e)),
                    None => None,
                }
            }
            crate::thir::ThirExprKind::TupleIndex { base, index } => {
                match self.resolve_thir_place(base) {
                    Some(Ok((base_val, base_ty, Some((slot, mut projs))))) => {
                        if let IrType::Tuple(elems) = &base_ty {
                            if let Some(elem_ty) = elems.get(*index) {
                                let elem_ty = elem_ty.clone();
                                let res = self.builder.fresh_value();
                                self.builder.push_instr(
                                    IrInstr::GetElement {
                                        result: res,
                                        base: base_val,
                                        index: *index,
                                        result_ty: elem_ty.clone(),
                                    },
                                    Some(elem_ty.clone()),
                                );
                                projs.push(*index);
                                return Some(Ok((res, elem_ty, Some((slot, projs)))));
                            }
                        }
                        self.try_lower_thir_expr(expr)
                            .map(|r| r.map(|(v, t)| (v, t, None)))
                    }
                    Some(Ok(_)) => self
                        .try_lower_thir_expr(expr)
                        .map(|r| r.map(|(v, t)| (v, t, None))),
                    Some(Err(e)) => Some(Err(e)),
                    None => None,
                }
            }
            _ => self
                .try_lower_thir_expr(expr)
                .map(|r| r.map(|(v, t)| (v, t, None))),
        }
    }

    /// Resolves an AST place expression without recording a `Read` on the root local.
    fn resolve_ast_place(&mut self, expr: &AstExpr) -> Result<ResolvedPlace, LowerError> {
        match expr {
            AstExpr::Ident(ident) => {
                let resolved = self.resolve_unqualified_name(&ident.name);
                if let Some((val, ty)) = self.load_scope_var(&resolved) {
                    let slot = self.scope_slots.get(&resolved).copied();
                    return Ok((val, ty, slot.map(|s| (s, Vec::new()))));
                }
                self.lower_expr(expr).map(|(v, t)| (v, t, None))
            }
            AstExpr::FieldAccess { base, field, .. } => {
                // `Kind.Variant` or `module.CONST`: the base names no local,
                // so the whole path is a value with no place (#191).
                if let AstExpr::Ident(id) = base.as_ref() {
                    if !self.names_local(&id.name) {
                        return self.lower_expr(expr).map(|(v, t)| (v, t, None));
                    }
                }
                if let Ok((base_val, base_ty, Some((slot, mut projs)))) =
                    self.resolve_ast_place(base)
                {
                    if let IrType::Struct { fields, .. } = &base_ty {
                        if let Some((idx, (_, f_ty))) =
                            fields.iter().enumerate().find(|(_, (n, _))| n == field)
                        {
                            let f_ty = f_ty.clone();
                            let res = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::GetField {
                                    result: res,
                                    base: base_val,
                                    field_index: idx,
                                    result_ty: f_ty.clone(),
                                },
                                Some(f_ty.clone()),
                            );
                            projs.push(idx);
                            return Ok((res, f_ty, Some((slot, projs))));
                        }
                    }
                }
                self.lower_expr(expr).map(|(v, t)| (v, t, None))
            }
            AstExpr::TupleIndex { base, index, .. } => {
                if let Ok((base_val, base_ty, Some((slot, mut projs)))) =
                    self.resolve_ast_place(base)
                {
                    if let IrType::Tuple(elems) = &base_ty {
                        if let Some(elem_ty) = elems.get(*index) {
                            let elem_ty = elem_ty.clone();
                            let res = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::GetElement {
                                    result: res,
                                    base: base_val,
                                    index: *index,
                                    result_ty: elem_ty.clone(),
                                },
                                Some(elem_ty.clone()),
                            );
                            projs.push(*index);
                            return Ok((res, elem_ty, Some((slot, projs))));
                        }
                    }
                }
                self.lower_expr(expr).map(|(v, t)| (v, t, None))
            }
            _ => self.lower_expr(expr).map(|(v, t)| (v, t, None)),
        }
    }

    /// The `drop` that a record or choice implements itself.
    fn find_destructor(&self, ty: &IrType) -> Option<String> {
        match ty {
            IrType::Struct { name, .. } | IrType::Enum { name, .. } => {
                self.module.find_drop_method(name).or_else(|| {
                    let of = instances::method_of(Some("Drop"), ty, "drop", self.module)?;
                    instances::instance(&of, ty, self.module).ok()
                })
            }
            _ => None,
        }
    }

    /// Whether dropping a `ty` may run code: it implements `Drop`, or holds a
    /// value that does. Which trait objects do is known once the program is
    /// lowered, so any may.
    fn needs_drop(&self, ty: &IrType) -> bool {
        self.has_destructors()
            && crate::pass::owned_drops::needs_drop(
                ty,
                self.module,
                &|t| self.find_destructor(t).is_some(),
                &|_| true,
                &mut HashSet::new(),
            )
    }

    fn resolve_struct_type_for_clone(&self, ty: &IrType) -> IrType {
        if let IrType::Struct { name, fields } = ty {
            if fields.is_empty() {
                if let Some(def_fields) = self
                    .local_struct_defs
                    .get(name)
                    .or_else(|| self.module.struct_def(name))
                {
                    return IrType::Struct {
                        name: name.clone(),
                        fields: def_fields.to_vec().into(),
                    };
                }
            }
        }
        ty.clone()
    }

    fn find_user_clone_method(&self, ty: &IrType) -> Option<String> {
        if let IrType::Struct { name, .. } = ty {
            let inherent = format!("{name}__clone");
            if self.fn_sigs.contains_key(&inherent) {
                return Some(inherent);
            }
        }
        if let Some(impls) = self.trait_dispatch.get("clone") {
            for (dispatch_ty, mangled) in impls {
                if dispatch_ty == ty {
                    return Some(mangled.clone());
                }
                if let (IrType::Struct { name: n1, .. }, IrType::Struct { name: n2, .. }) =
                    (dispatch_ty, ty)
                {
                    if n1 == n2 {
                        return Some(mangled.clone());
                    }
                }
                if let (IrType::Enum { name: n1, .. }, IrType::Enum { name: n2, .. }) =
                    (dispatch_ty, ty)
                {
                    if n1 == n2 {
                        return Some(mangled.clone());
                    }
                }
            }
        }
        let of = instances::method_of(None, ty, "clone", self.module)?;
        instances::instance(&of, ty, self.module).ok()
    }

    fn emit_clone_method_call_ast(
        &mut self,
        base: &AstExpr,
        base_val: ValueId,
        base_ty: IrType,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let Some((slot, projs, _)) = self.resolve_ast_place_slot_only(base) {
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Read {
                    slot,
                    projections: projs,
                },
                span.start.0,
                span.end.0,
            );
        }
        self.emit_clone_call_common(base_val, base_ty, span)
    }

    pub(super) fn emit_clone_method_call_thir(
        &mut self,
        base: &crate::thir::ThirExpr,
        base_val: ValueId,
        base_ty: IrType,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let Some((slot, projs, _)) = self.resolve_thir_place_slot_only(base) {
            self.builder.record_place_event(
                crate::ir::function::PlaceEventKind::Read {
                    slot,
                    projections: projs,
                },
                span.start.0,
                span.end.0,
            );
        }
        self.emit_clone_call_common(base_val, base_ty, span)
    }

    fn emit_clone_call_common(
        &mut self,
        base_val: ValueId,
        base_ty: IrType,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        if base_ty.is_copy_type_with_defs(
            Some(&self.module.enum_defs),
            Some(&self.module.copy_structs),
        ) {
            return Ok((self.own_array(base_val, &base_ty, false), base_ty));
        }
        let resolved_ty = self.resolve_struct_type_for_clone(&base_ty);
        let callee = self.ensure_clone_fn(&resolved_ty, span)?;
        let res = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::Call {
                result: Some(res),
                callee,
                args: vec![base_val],
                result_ty: Some(resolved_ty.clone()),
            },
            Some(resolved_ty.clone()),
        );
        Ok((res, resolved_ty))
    }

    fn ensure_clone_fn(&mut self, ty: &IrType, span: Span) -> Result<String, LowerError> {
        let resolved_ty = self.resolve_struct_type_for_clone(ty);
        if matches!(&resolved_ty, IrType::Struct { .. })
            && self.find_destructor(&resolved_ty).is_some()
        {
            return Err(LowerError::rich(
                "E0277",
                crate::diagnostics::Diagnostic::error(format!(
                    "`{}` implements `Drop` and cannot be cloned automatically",
                    resolved_ty
                ))
                .with_primary_span(span.start.0, span.end.0, Some("cannot auto-clone `Drop` record".into()))
                .with_help("implement an explicit `clone` method (`def clone(&self) -> Self`) if duplicating this resource is safe".to_string()),
            ));
        }
        let fn_name = format!(
            "__iris_clone__{}",
            crate::lower::types::mangle_ir_type(&resolved_ty)
        );
        if self.mono_cache.borrow().contains(&fn_name)
            || self.module.function_index.contains_key(&fn_name)
        {
            return Ok(fn_name);
        }
        self.mono_cache.borrow_mut().insert(fn_name.clone());
        self.mono_sigs
            .borrow_mut()
            .insert(fn_name.clone(), resolved_ty.clone());
        CURRENT_SHARED_REF_PARAMS.with(|m| {
            m.borrow_mut().insert(fn_name.clone(), vec![true]);
        });

        let mut b = crate::ir::module::IrFunctionBuilder::new(
            fn_name.clone(),
            vec![crate::ir::function::Param {
                name: "src".into(),
                ty: resolved_ty.clone(),
            }],
            resolved_ty.clone(),
        );
        let entry = b.create_block(Some("entry"));
        let src = b.add_block_param(entry, Some("src"), resolved_ty.clone());
        b.set_current_block(entry);
        let cloned = self.emit_clone_body_in_builder(&mut b, src, &resolved_ty, span)?;
        b.push_instr(
            IrInstr::Return {
                values: vec![cloned],
            },
            None,
        );
        self.lifted_fns.borrow_mut().push(b.build());
        Ok(fn_name)
    }

    fn emit_clone_child_in_builder(
        &mut self,
        b: &mut crate::ir::module::IrFunctionBuilder,
        val: ValueId,
        ty: &IrType,
        span: Span,
    ) -> Result<ValueId, LowerError> {
        let resolved_ty = self.resolve_struct_type_for_clone(ty);
        if resolved_ty.is_copy_type_with_defs(
            Some(&self.module.enum_defs),
            Some(&self.module.copy_structs),
        ) {
            return Ok(val);
        }
        let callee = if let Some(user_clone) = self.find_user_clone_method(&resolved_ty) {
            user_clone
        } else {
            self.ensure_clone_fn(&resolved_ty, span)?
        };
        let res = b.fresh_value();
        b.push_instr(
            IrInstr::Call {
                result: Some(res),
                callee,
                args: vec![val],
                result_ty: Some(resolved_ty.clone()),
            },
            Some(resolved_ty),
        );
        Ok(res)
    }

    fn emit_clone_body_in_builder(
        &mut self,
        b: &mut crate::ir::module::IrFunctionBuilder,
        val: ValueId,
        ty: &IrType,
        span: Span,
    ) -> Result<ValueId, LowerError> {
        if ty.is_copy_type_with_defs(
            Some(&self.module.enum_defs),
            Some(&self.module.copy_structs),
        ) {
            return Ok(val);
        }
        match ty {
            IrType::Str => {
                let empty = b.fresh_value();
                b.push_instr(
                    IrInstr::ConstStr {
                        result: empty,
                        value: String::new(),
                    },
                    Some(IrType::Str),
                );
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::StrConcat {
                        result: out,
                        lhs: val,
                        rhs: empty,
                    },
                    Some(IrType::Str),
                );
                Ok(out)
            }
            IrType::Struct { fields, .. } => {
                let mut cloned_fields = Vec::with_capacity(fields.len());
                for (idx, (_, fty)) in fields.iter().enumerate() {
                    let fv = b.fresh_value();
                    b.push_instr(
                        IrInstr::GetField {
                            result: fv,
                            base: val,
                            field_index: idx,
                            result_ty: fty.clone(),
                        },
                        Some(fty.clone()),
                    );
                    let cfv = self.emit_clone_child_in_builder(b, fv, fty, span)?;
                    cloned_fields.push(cfv);
                }
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeStruct {
                        result: out,
                        fields: cloned_fields,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                Ok(out)
            }
            IrType::Tuple(elems) => {
                if elems.is_empty() {
                    return Ok(val);
                }
                let mut cloned_elems = Vec::with_capacity(elems.len());
                for (idx, ety) in elems.iter().enumerate() {
                    let ev = b.fresh_value();
                    b.push_instr(
                        IrInstr::GetElement {
                            result: ev,
                            base: val,
                            index: idx,
                            result_ty: ety.clone(),
                        },
                        Some(ety.clone()),
                    );
                    let cev = self.emit_clone_child_in_builder(b, ev, ety, span)?;
                    cloned_elems.push(cev);
                }
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeTuple {
                        result: out,
                        elements: cloned_elems,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                Ok(out)
            }
            IrType::Array {
                elem: elem_ty,
                len: size,
            } => {
                let i64_ty = IrType::Scalar(DType::I64);
                let mut cloned_elems = Vec::with_capacity(*size);
                for idx in 0..*size {
                    let idx_v = b.fresh_value();
                    b.push_instr(
                        IrInstr::ConstInt {
                            result: idx_v,
                            value: idx as i64,
                            ty: i64_ty.clone(),
                        },
                        Some(i64_ty.clone()),
                    );
                    let ev = b.fresh_value();
                    b.push_instr(
                        IrInstr::ArrayLoad {
                            result: ev,
                            array: val,
                            index: idx_v,
                            elem_ty: (**elem_ty).clone(),
                        },
                        Some((**elem_ty).clone()),
                    );
                    let cev = self.emit_clone_child_in_builder(b, ev, elem_ty, span)?;
                    cloned_elems.push(cev);
                }
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::AllocArray {
                        result: out,
                        elem_ty: (**elem_ty).clone(),
                        size: *size,
                        init: cloned_elems,
                    },
                    Some(ty.clone()),
                );
                Ok(out)
            }
            IrType::Option(inner) => {
                let is_some = b.fresh_value();
                let bool_ty = IrType::Scalar(DType::Bool);
                b.push_instr(
                    IrInstr::IsSome {
                        result: is_some,
                        operand: val,
                    },
                    Some(bool_ty),
                );
                let some_bb = b.create_block(Some("clone_some"));
                let none_bb = b.create_block(Some("clone_none"));
                let merge_bb = b.create_block(Some("clone_opt_merge"));
                b.push_instr(
                    IrInstr::CondBr {
                        cond: is_some,
                        then_block: some_bb,
                        then_args: vec![],
                        else_block: none_bb,
                        else_args: vec![],
                    },
                    None,
                );
                b.set_current_block(some_bb);
                let un = b.fresh_value();
                b.push_instr(
                    IrInstr::OptionUnwrap {
                        result: un,
                        operand: val,
                        result_ty: (**inner).clone(),
                    },
                    Some((**inner).clone()),
                );
                let cloned_in = self.emit_clone_child_in_builder(b, un, inner, span)?;
                let some_out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeSome {
                        result: some_out,
                        value: cloned_in,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: merge_bb,
                        args: vec![some_out],
                    },
                    None,
                );
                b.set_current_block(none_bb);
                let none_out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeNone {
                        result: none_out,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: merge_bb,
                        args: vec![none_out],
                    },
                    None,
                );
                let merged = b.add_block_param(merge_bb, Some("cloned_opt"), ty.clone());
                b.set_current_block(merge_bb);
                Ok(merged)
            }
            IrType::ResultType(ok_ty, err_ty) => {
                let is_ok = b.fresh_value();
                let bool_ty = IrType::Scalar(DType::Bool);
                b.push_instr(
                    IrInstr::IsOk {
                        result: is_ok,
                        operand: val,
                    },
                    Some(bool_ty),
                );
                let ok_bb = b.create_block(Some("clone_ok"));
                let err_bb = b.create_block(Some("clone_err"));
                let merge_bb = b.create_block(Some("clone_res_merge"));
                b.push_instr(
                    IrInstr::CondBr {
                        cond: is_ok,
                        then_block: ok_bb,
                        then_args: vec![],
                        else_block: err_bb,
                        else_args: vec![],
                    },
                    None,
                );
                b.set_current_block(ok_bb);
                let ok_v = b.fresh_value();
                b.push_instr(
                    IrInstr::ResultUnwrap {
                        result: ok_v,
                        operand: val,
                        result_ty: (**ok_ty).clone(),
                    },
                    Some((**ok_ty).clone()),
                );
                let cloned_ok = self.emit_clone_child_in_builder(b, ok_v, ok_ty, span)?;
                let ok_out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeOk {
                        result: ok_out,
                        value: cloned_ok,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: merge_bb,
                        args: vec![ok_out],
                    },
                    None,
                );
                b.set_current_block(err_bb);
                let err_v = b.fresh_value();
                b.push_instr(
                    IrInstr::ResultUnwrapErr {
                        result: err_v,
                        operand: val,
                        result_ty: (**err_ty).clone(),
                    },
                    Some((**err_ty).clone()),
                );
                let cloned_err = self.emit_clone_child_in_builder(b, err_v, err_ty, span)?;
                let err_out = b.fresh_value();
                b.push_instr(
                    IrInstr::MakeErr {
                        result: err_out,
                        value: cloned_err,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: merge_bb,
                        args: vec![err_out],
                    },
                    None,
                );
                let merged = b.add_block_param(merge_bb, Some("cloned_res"), ty.clone());
                b.set_current_block(merge_bb);
                Ok(merged)
            }
            IrType::Enum { name, .. } => {
                let Some((_, variants_fields)) = self.module.enum_defs.get(name).cloned() else {
                    return Ok(val);
                };
                if variants_fields.is_empty() {
                    return Ok(val);
                }
                let mut arm_bbs = Vec::with_capacity(variants_fields.len());
                for idx in 0..variants_fields.len() {
                    arm_bbs.push(b.create_block(Some(&format!("clone_arm_{idx}"))));
                }
                let merge_bb = b.create_block(Some("clone_enum_merge"));
                let arms = arm_bbs.iter().copied().enumerate().collect();
                b.push_instr(
                    IrInstr::SwitchVariant {
                        scrutinee: val,
                        arms,
                        default_block: None,
                    },
                    None,
                );
                for (v_idx, field_tys) in variants_fields.into_iter().enumerate() {
                    b.set_current_block(arm_bbs[v_idx]);
                    let mut cloned_fields = Vec::with_capacity(field_tys.len());
                    for (f_idx, f_ty) in field_tys.iter().enumerate() {
                        let fv = b.fresh_value();
                        b.push_instr(
                            IrInstr::ExtractVariantField {
                                result: fv,
                                operand: val,
                                variant_idx: v_idx,
                                field_idx: f_idx,
                                result_ty: f_ty.clone(),
                            },
                            Some(f_ty.clone()),
                        );
                        let cfv = self.emit_clone_child_in_builder(b, fv, f_ty, span)?;
                        cloned_fields.push(cfv);
                    }
                    let mv = b.fresh_value();
                    b.push_instr(
                        IrInstr::MakeVariant {
                            result: mv,
                            variant_idx: v_idx,
                            fields: cloned_fields,
                            result_ty: ty.clone(),
                        },
                        Some(ty.clone()),
                    );
                    b.push_instr(
                        IrInstr::Br {
                            target: merge_bb,
                            args: vec![mv],
                        },
                        None,
                    );
                }
                let merged = b.add_block_param(merge_bb, Some("cloned_enum"), ty.clone());
                b.set_current_block(merge_bb);
                Ok(merged)
            }
            IrType::List(elem_ty) => {
                let i64_ty = IrType::Scalar(DType::I64);
                let bool_ty = IrType::Scalar(DType::Bool);
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::ListNew {
                        result: out,
                        elem_ty: (**elem_ty).clone(),
                    },
                    Some(ty.clone()),
                );
                let len = b.fresh_value();
                b.push_instr(
                    IrInstr::ListLen {
                        result: len,
                        list: val,
                    },
                    Some(i64_ty.clone()),
                );
                let zero = b.fresh_value();
                b.push_instr(
                    IrInstr::ConstInt {
                        result: zero,
                        value: 0,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty.clone()),
                );
                let cond_bb = b.create_block(Some("clone_list_cond"));
                let body_bb = b.create_block(Some("clone_list_body"));
                let done_bb = b.create_block(Some("clone_list_done"));
                let idx = b.add_block_param(cond_bb, Some("idx"), i64_ty.clone());
                b.push_instr(
                    IrInstr::Br {
                        target: cond_bb,
                        args: vec![zero],
                    },
                    None,
                );
                b.set_current_block(cond_bb);
                let cond = b.fresh_value();
                b.push_instr(
                    IrInstr::BinOp {
                        result: cond,
                        op: BinOp::CmpLt,
                        lhs: idx,
                        rhs: len,
                        ty: bool_ty.clone(),
                    },
                    Some(bool_ty),
                );
                b.push_instr(
                    IrInstr::CondBr {
                        cond,
                        then_block: body_bb,
                        then_args: vec![],
                        else_block: done_bb,
                        else_args: vec![],
                    },
                    None,
                );
                b.set_current_block(body_bb);
                let elem = b.fresh_value();
                b.push_instr(
                    IrInstr::ListGet {
                        result: elem,
                        list: val,
                        index: idx,
                        elem_ty: (**elem_ty).clone(),
                    },
                    Some((**elem_ty).clone()),
                );
                let celem = self.emit_clone_child_in_builder(b, elem, elem_ty, span)?;
                b.push_instr(
                    IrInstr::ListPush {
                        list: out,
                        value: celem,
                    },
                    None,
                );
                let one = b.fresh_value();
                b.push_instr(
                    IrInstr::ConstInt {
                        result: one,
                        value: 1,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty.clone()),
                );
                let next = b.fresh_value();
                b.push_instr(
                    IrInstr::BinOp {
                        result: next,
                        op: BinOp::Add,
                        lhs: idx,
                        rhs: one,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: cond_bb,
                        args: vec![next],
                    },
                    None,
                );
                b.set_current_block(done_bb);
                Ok(out)
            }
            IrType::Map(key_ty, val_ty) => {
                let i64_ty = IrType::Scalar(DType::I64);
                let bool_ty = IrType::Scalar(DType::Bool);
                let out = b.fresh_value();
                b.push_instr(
                    IrInstr::MapNew {
                        result: out,
                        key_ty: (**key_ty).clone(),
                        val_ty: (**val_ty).clone(),
                    },
                    Some(ty.clone()),
                );
                let keys = b.fresh_value();
                let keys_ty = IrType::List(Box::new(IrType::Str));
                b.push_instr(
                    IrInstr::MapKeys {
                        result: keys,
                        map: val,
                    },
                    Some(keys_ty),
                );
                let vals = b.fresh_value();
                let vals_ty = IrType::List(val_ty.clone());
                b.push_instr(
                    IrInstr::MapValues {
                        result: vals,
                        map: val,
                    },
                    Some(vals_ty),
                );
                let len = b.fresh_value();
                b.push_instr(
                    IrInstr::ListLen {
                        result: len,
                        list: keys,
                    },
                    Some(i64_ty.clone()),
                );
                let zero = b.fresh_value();
                b.push_instr(
                    IrInstr::ConstInt {
                        result: zero,
                        value: 0,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty.clone()),
                );
                let cond_bb = b.create_block(Some("clone_map_cond"));
                let body_bb = b.create_block(Some("clone_map_body"));
                let done_bb = b.create_block(Some("clone_map_done"));
                let idx = b.add_block_param(cond_bb, Some("idx"), i64_ty.clone());
                b.push_instr(
                    IrInstr::Br {
                        target: cond_bb,
                        args: vec![zero],
                    },
                    None,
                );
                b.set_current_block(cond_bb);
                let cond = b.fresh_value();
                b.push_instr(
                    IrInstr::BinOp {
                        result: cond,
                        op: BinOp::CmpLt,
                        lhs: idx,
                        rhs: len,
                        ty: bool_ty.clone(),
                    },
                    Some(bool_ty),
                );
                b.push_instr(
                    IrInstr::CondBr {
                        cond,
                        then_block: body_bb,
                        then_args: vec![],
                        else_block: done_bb,
                        else_args: vec![],
                    },
                    None,
                );
                b.set_current_block(body_bb);
                let k = b.fresh_value();
                b.push_instr(
                    IrInstr::ListGet {
                        result: k,
                        list: keys,
                        index: idx,
                        elem_ty: IrType::Str,
                    },
                    Some(IrType::Str),
                );
                let ck = self.emit_clone_child_in_builder(b, k, &IrType::Str, span)?;
                let v = b.fresh_value();
                b.push_instr(
                    IrInstr::ListGet {
                        result: v,
                        list: vals,
                        index: idx,
                        elem_ty: (**val_ty).clone(),
                    },
                    Some((**val_ty).clone()),
                );
                let cv = self.emit_clone_child_in_builder(b, v, val_ty, span)?;
                b.push_instr(
                    IrInstr::MapSet {
                        map: out,
                        key: ck,
                        value: cv,
                    },
                    None,
                );
                let one = b.fresh_value();
                b.push_instr(
                    IrInstr::ConstInt {
                        result: one,
                        value: 1,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty.clone()),
                );
                let next = b.fresh_value();
                b.push_instr(
                    IrInstr::BinOp {
                        result: next,
                        op: BinOp::Add,
                        lhs: idx,
                        rhs: one,
                        ty: i64_ty.clone(),
                    },
                    Some(i64_ty),
                );
                b.push_instr(
                    IrInstr::Br {
                        target: cond_bb,
                        args: vec![next],
                    },
                    None,
                );
                b.set_current_block(done_bb);
                Ok(out)
            }
            _ => Err(LowerError::rich(
                "E0277",
                crate::diagnostics::Diagnostic::error(format!(
                    "type `{}` does not implement automatic `.clone()`",
                    ty
                ))
                .with_primary_span(
                    span.start.0,
                    span.end.0,
                    Some("`.clone()` is not supported for this type".into()),
                ),
            )),
        }
    }

    /// Enters a new explicit lexical drop scope and emits `IrInstr::EnterScope`.
    fn enter_drop_scope(&mut self) -> crate::ir::function::ScopeId {
        let parent = self.drop_scope_stack.last().copied();
        let scope = self.builder.alloc_drop_scope(parent);
        self.drop_scope_depths
            .push((self.drop_stack.len(), self.hidden.len()));
        self.drop_scope_stack.push(scope);
        if !self.builder.is_current_block_terminated() {
            self.builder.push_instr(IrInstr::EnterScope { scope }, None);
        }
        scope
    }

    /// `name` was just bound to `val`, which is its own: `drop` runs where
    /// the scope ends, unless the value has been given away by then.
    fn own_binding(&mut self, name: &str, val: ValueId, ty: &IrType) {
        if !self.needs_drop(ty) {
            return;
        }
        self.mark_owned(val, ty);
        let var = self
            .scope_slots
            .get(name)
            .filter(|_| name != "_")
            .map(|slot| (name.to_string(), *slot));
        self.drop_stack.push(AtExit::Drop(ScopeDrop {
            var,
            val,
            ty: ty.clone(),
        }));
    }

    /// A variable is given `val` by value, so it may not be an element that
    /// its container still owns. The standard library reads elements without
    /// `&`, and only looks at them.
    fn mark_owned(&mut self, val: ValueId, ty: &IrType) {
        if !self.in_stdlib && self.needs_drop(ty) {
            self.builder.mark_owned_binding(val);
        }
    }

    /// A parameter of this function, whose value is `val`: the function owns
    /// it unless it is declared `&T`. What a parameter of function type does
    /// with its own arguments is kept too.
    fn own_parameter(&mut self, name: &str, val: ValueId, ty: &IrType, declared: &AstType) {
        if is_shared_ref_ast_ty(declared) || is_mut_ref_ast_ty(declared) {
            if self.needs_drop(ty) {
                self.builder.place_meta_mut().borrowed_params.insert(val);
            }
            return;
        }
        self.own_binding(name, val, ty);
        if let AstType::Fn { params, .. } = declared {
            if self.has_destructors() {
                let by_value = params
                    .iter()
                    .map(|p| !is_shared_ref_ast_ty(p) && !is_mut_ref_ast_ty(p))
                    .collect();
                self.builder
                    .place_meta_mut()
                    .closure_params
                    .insert(val, by_value);
            }
        }
    }

    /// Keeps a value without a name until the scope ends: `when lock() {
    /// some(l) => ..` holds `l` for the whole arm, and `val r = &make()`
    /// lends a value that has to outlive `r`.
    fn hold_temporary(&mut self, val: ValueId, ty: &IrType) {
        if self.needs_drop(ty) && !self.builder.derives_from_named_place(val) {
            self.drop_stack.push(AtExit::Drop(ScopeDrop {
                var: None,
                val,
                ty: ty.clone(),
            }));
        }
    }

    /// `val r = &make()`: holds what `val` lends for as long as `r` is there.
    fn hold_lent(&mut self, val: ValueId, ty: &IrType) {
        let lent = match self.builder.defining_instr(val) {
            Some(IrInstr::Borrow { place, .. }) => *place,
            _ => val,
        };
        self.hold_temporary(lent, ty);
    }

    /// What `entry` holds now.
    fn resolve_drop_value(&mut self, entry: &ScopeDrop) -> (ValueId, IrType) {
        let Some((name, slot)) = &entry.var else {
            return (entry.val, entry.ty.clone());
        };
        let (var, cell) = if self.scope_slots.get(name) == Some(slot) {
            (self.scope.get(name), self.cell_vars.get(name))
        } else {
            match self.hidden.iter().rev().find(|h| h.slot == Some(*slot)) {
                Some(was) => (was.var.as_ref(), was.cell.as_ref()),
                None => (None, None),
            }
        };
        match (cell.cloned(), var.cloned()) {
            (Some((cell, ty)), _) => {
                let loaded = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::CellLoad {
                        result: loaded,
                        cell,
                        result_ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                (loaded, ty)
            }
            (None, Some(var)) => var,
            (None, None) => (entry.val, entry.ty.clone()),
        }
    }

    /// Exits the current explicit lexical drop scope and emits `IrInstr::ExitScope`.
    fn exit_drop_scope(&mut self) {
        if let Some((drops, hidden)) = self.drop_scope_depths.pop() {
            self.drop_stack.truncate(drops);
            self.unhide_variables(hidden);
        }
        if let Some(scope) = self.drop_scope_stack.pop() {
            if !self.builder.is_current_block_terminated() {
                self.builder.push_instr(IrInstr::ExitScope { scope }, None);
            }
        }
    }

    /// Exits a lexical block scope, emitting LIFO `IrInstr::Drop`s for locals registered since
    /// entering that scope (excluding `keep`).
    fn exit_drop_scope_with_drops(&mut self, keep: &[ValueId]) -> Result<(), LowerError> {
        let depth = self
            .drop_scope_depths
            .last()
            .map_or(self.drop_stack.len(), |(drops, _)| *drops);
        self.leave_scopes(depth, keep)?;
        self.exit_drop_scope();
        Ok(())
    }

    /// Emits what runs on the way out of the scopes opened since `depth`,
    /// newest first: `drop` for the values they own, except `kept`, and the
    /// `defer`s that were reached.
    fn leave_scopes(&mut self, depth: usize, kept: &[ValueId]) -> Result<(), LowerError> {
        for at in (depth..self.drop_stack.len()).rev() {
            if self.builder.is_current_block_terminated() {
                break;
            }
            // A `return` in a deferred block runs only what is older.
            let newer = self.drop_stack.split_off(at);
            let done = match &newer[0] {
                AtExit::Drop(entry) => {
                    let (value, ty) = self.resolve_drop_value(entry);
                    // Ownership goes to whoever receives the value.
                    if !kept.contains(&value) {
                        self.emit_drop(value, ty);
                    }
                    Ok(())
                }
                AtExit::DeferAst(expr, hidden) => {
                    self.with_variables_at(*hidden, |this| this.lower_expr(expr).map(|_| ()))
                }
                AtExit::DeferThir(expr, hidden) => self
                    .with_variables_at(*hidden, |this| this.lower_thir_expr_req(expr).map(|_| ())),
                AtExit::Handlers(closures) => {
                    let closures = closures.clone();
                    self.builder
                        .push_instr(IrInstr::PopHandler { closures }, None);
                    Ok(())
                }
            };
            self.drop_stack.extend(newer);
            done?;
        }
        Ok(())
    }

    /// Runs `body` with every name meaning what it did when `hidden` was
    /// `depth` long. What `body` assigns stays assigned.
    fn with_variables_at<T>(
        &mut self,
        depth: usize,
        body: impl FnOnce(&mut Self) -> Result<T, LowerError>,
    ) -> Result<T, LowerError> {
        let end = self.hidden.len();
        for i in (depth..end).rev() {
            self.swap_hidden(i);
        }
        let result = body(self);
        self.unhide_variables(end);
        for i in depth..end {
            self.swap_hidden(i);
        }
        result
    }

    /// Exchanges the variable at `hidden[i]` with the one that has its name.
    fn swap_hidden(&mut self, i: usize) {
        let name = self.hidden[i].name.clone();
        let var = self.scope.remove(&name);
        let slot = self.scope_slots.remove(&name);
        let cell = self.cell_vars.remove(&name);
        let was = &mut self.hidden[i];
        let var = std::mem::replace(&mut was.var, var);
        let slot = std::mem::replace(&mut was.slot, slot);
        let cell = std::mem::replace(&mut was.cell, cell);
        if let Some(var) = var {
            self.scope.insert(name.clone(), var);
        }
        if let Some(slot) = slot {
            self.scope_slots.insert(name.clone(), slot);
        }
        if let Some(cell) = cell {
            self.cell_vars.insert(name, cell);
        }
    }

    /// The variables as they are now, by the names they had when `hidden`
    /// was `depth` long.
    fn variables_at(&self, depth: usize) -> Variables {
        let mut vars = self.scope.clone();
        for h in self.hidden[depth.min(self.hidden.len())..].iter().rev() {
            if let Some(var) = &h.var {
                vars.insert(h.name.clone(), var.clone());
            }
        }
        vars
    }

    /// Marks the place where `value` is dropped if it is still owned there;
    /// `OwnedDrops` decides that.
    fn emit_drop(&mut self, value: ValueId, ty: IrType) {
        let drop_fn = self.find_destructor(&ty).unwrap_or_default();
        self.builder
            .push_instr(IrInstr::Drop { value, drop_fn, ty }, None);
    }

    /// `name = new`: what the variable held is dropped here, unless it is
    /// `new` itself (`d = deque_push_back(d, x)`). A cell drops it when it is
    /// written.
    fn drop_before_reassign(&mut self, name: &str, new: ValueId) {
        let resolved = self.resolve_unqualified_name(name);
        let old = self
            .scope
            .get(name)
            .or_else(|| self.scope.get(&resolved))
            .cloned();
        if let Some((value, ty)) = old {
            if value != new && self.needs_drop(&ty) {
                self.emit_drop(value, ty);
            }
        }
    }

    /// Whether `recv.method(..)` names a method of the receiver's own type: an
    /// inherent or trait method of its record, or a method of its `dyn`
    /// trait. That method is called. A free function of the same name is
    /// tried as an extension method only when the type has none: it was
    /// tried first, so `m.make(5)` called `def make(id: i64)` and failed.
    pub(super) fn receiver_has_own_method(&self, recv_ty: &IrType, method: &str) -> bool {
        match recv_ty {
            IrType::TraitObject { name, methods } => {
                methods.iter().any(|m| m.name == method)
                    || self
                        .module
                        .trait_def(name)
                        .is_some_and(|ms| ms.iter().any(|m| m.name == method))
            }
            IrType::MutRef(inner) => self.receiver_has_own_method(inner, method),
            ty => {
                let impls = self.trait_dispatch.get(method);
                dotted::method_of(impls, ty, method, self.module).is_some()
            }
        }
    }

    /// Whether any type of the program runs code when it is dropped.
    fn has_destructors(&self) -> bool {
        self.module
            .trait_impl_methods()
            .get("Drop")
            .is_some_and(|impls| !impls.is_empty())
            || instances::any_destructor()
    }

    /// `e`, whose value a statement discards, with the value discarded where
    /// it is made: `if c { a() } else { b() };` as `if c { a(); } else {
    /// b(); };`. The value of the whole `if` or `when` is one of several, and
    /// which of them had to be dropped was not known after it (#163).
    fn discard_branches_thir(&self, e: &crate::thir::ThirExpr) -> Option<crate::thir::ThirExpr> {
        use crate::thir::{ThirBlock, ThirExpr, ThirExprKind as K, ThirStmt, ThirStmtKind};
        fn discard_tail(b: &ThirBlock) -> ThirBlock {
            let mut b = b.clone();
            if let Some(tail) = b.tail.take() {
                b.stmts.push(ThirStmt {
                    span: tail.span,
                    kind: ThirStmtKind::Expr(*tail),
                });
            }
            b
        }
        let kind = match &e.kind {
            K::If {
                cond,
                then_block,
                else_block,
            } if then_block.tail.is_some()
                || else_block.as_ref().is_some_and(|b| b.tail.is_some()) =>
            {
                K::If {
                    cond: cond.clone(),
                    then_block: discard_tail(then_block),
                    else_block: else_block.as_ref().map(discard_tail),
                }
            }
            K::When { scrutinee, arms } => K::When {
                scrutinee: scrutinee.clone(),
                arms: arms
                    .iter()
                    .map(|arm| {
                        let body = ThirBlock {
                            scope_id: 0,
                            stmts: vec![ThirStmt {
                                span: arm.body.span,
                                kind: ThirStmtKind::Expr(arm.body.clone()),
                            }],
                            tail: None,
                            span: arm.body.span,
                        };
                        crate::thir::ThirArm {
                            body: ThirExpr {
                                kind: K::Block(body),
                                ty: crate::thir::ThirType::Open,
                                span: arm.body.span,
                            },
                            ..arm.clone()
                        }
                    })
                    .collect(),
            },
            K::Block(b) if b.tail.is_some() => K::Block(discard_tail(b)),
            K::Unsafe(inner) => K::Unsafe(Box::new(self.discard_branches_thir(inner)?)),
            _ => return None,
        };
        Some(ThirExpr {
            kind,
            ty: crate::thir::ThirType::Open,
            span: e.span,
        })
    }

    /// Lowers `code`, whose value nothing uses.
    fn lower_discarded(&mut self, code: Code) -> Result<(), LowerError> {
        match code {
            Code::Ast(e) => {
                let by_branch = self.discard_branches_ast(e);
                match by_branch.as_ref().unwrap_or(e) {
                    AstExpr::Block(block) => self.lower_block(block).map(|_| ()),
                    e => self.lower_expr(e).map(|_| ()),
                }
            }
            Code::Thir(e) => {
                let by_branch = self.discard_branches_thir(e);
                self.lower_thir_expr_req(by_branch.as_ref().unwrap_or(e))
                    .map(|_| ())
            }
            Code::AstBlock(_) | Code::ThirBlock(_) => self.lower_code(code, false).map(|_| ()),
        }
    }

    /// AST counterpart of `discard_branches_thir`.
    fn discard_branches_ast(&self, e: &AstExpr) -> Option<AstExpr> {
        fn discard_tail(b: &AstBlock) -> AstBlock {
            let mut b = b.clone();
            if let Some(tail) = b.tail.take() {
                b.stmts.push(AstStmt::Expr(tail));
            }
            b
        }
        Some(match e {
            AstExpr::If {
                cond,
                then_block,
                else_block,
                span,
            } if then_block.tail.is_some()
                || else_block.as_ref().is_some_and(|b| b.tail.is_some()) =>
            {
                AstExpr::If {
                    cond: cond.clone(),
                    then_block: discard_tail(then_block),
                    else_block: else_block.as_ref().map(discard_tail),
                    span: *span,
                }
            }
            AstExpr::When {
                scrutinee,
                arms,
                span,
            } => {
                let mut arms = arms.clone();
                for arm in &mut arms {
                    let at = arm.body.span();
                    let body =
                        std::mem::replace(&mut *arm.body, AstExpr::IntLit { value: 0, span: at });
                    *arm.body = AstExpr::Block(AstBlock {
                        scope_id: 0,
                        stmts: vec![AstStmt::Expr(Box::new(body))],
                        tail: None,
                        span: at,
                    });
                }
                AstExpr::When {
                    scrutinee: scrutinee.clone(),
                    arms,
                    span: *span,
                }
            }
            AstExpr::Block(b) if b.tail.is_some() => AstExpr::Block(discard_tail(b)),
            AstExpr::Unsafe { body, span } => AstExpr::Unsafe {
                body: Box::new(self.discard_branches_ast(body)?),
                span: *span,
            },
            _ => return None,
        })
    }

    /// Emits what runs on the way out of the function, which returns `kept`.
    fn leave_function(&mut self, kept: &[ValueId]) -> Result<(), LowerError> {
        self.leave_scopes(0, kept)
    }

    /// A real unit value (`0`) for a construct that yields nothing.
    ///
    /// The fallback used to be a bare `fresh_value()` -- a `ValueId` that no
    /// instruction ever defines. Anything that then consumed it failed
    /// validation with "variable '%N' is used before it has been assigned a
    /// value", pointing at an internal SSA name rather than at the source. A
    /// `when` arm with a braced body (`{ a = 1; }`) has no tail expression and
    /// so hit this on every backend path -- enum, option and result alike.
    /// See known-issues #3.
    ///
    /// When the current block is already terminated no instruction can be
    /// emitted, and the value is unreachable by construction, so the phantom is
    /// harmless and retained for that case only.
    fn emit_unit_value(&mut self) -> (ValueId, IrType) {
        let ty = IrType::Scalar(DType::I64);
        let v = self.builder.fresh_value();
        if !self.builder.is_current_block_terminated() {
            self.builder.push_instr(
                IrInstr::ConstInt {
                    result: v,
                    value: 0,
                    ty: ty.clone(),
                },
                Some(ty.clone()),
            );
        }
        (v, ty)
    }

    fn resolve_ty(&self, ty: &AstType) -> Result<IrType, LowerError> {
        resolve_ast_type_with_subs(ty, &self.type_param_subs, self.module)
    }

    /// The type of `expr` without lowering it: the checker's, else what its
    /// shape says (a literal, a bound name, a tuple of those); `None` when
    /// neither knows.
    fn infer_ast_expr_type_simple(&self, expr: &AstExpr) -> Option<IrType> {
        if let Some(t) = self.typeck_type(expr.span()) {
            return Some(t);
        }
        match expr {
            AstExpr::IntLit { .. } => Some(IrType::Scalar(DType::I64)),
            AstExpr::FloatLit { .. } => Some(IrType::Scalar(DType::F64)),
            AstExpr::BoolLit { .. } => Some(IrType::Scalar(DType::Bool)),
            AstExpr::StringLit { .. } => Some(IrType::Str),
            AstExpr::Ident(ident) => {
                let resolved_name = self.resolve_unqualified_name(&ident.name);
                self.scope.get(&resolved_name).map(|(_, ty)| ty.clone())
            }
            AstExpr::Tuple { elements, .. } if elements.is_empty() => Some(types::unit_type()),
            AstExpr::Tuple { elements, .. } => Some(IrType::Tuple(
                elements
                    .iter()
                    .map(|e| self.infer_ast_expr_type_simple(e))
                    .collect::<Option<_>>()?,
            )),
            AstExpr::MapLiteral { entries, .. } => {
                let (k, v) = entries.first()?;
                Some(IrType::Map(
                    Box::new(self.infer_ast_expr_type_simple(k)?),
                    Box::new(self.infer_ast_expr_type_simple(v)?),
                ))
            }
            _ => None,
        }
    }

    fn infer_thir_expr_type_simple(&self, expr: &crate::thir::ThirExpr) -> Option<IrType> {
        if let Some(t) = self.typeck_type(expr.span) {
            return Some(t);
        }
        match &expr.kind {
            crate::thir::ThirExprKind::Literal(crate::thir::ThirLiteral::Int(_)) => {
                Some(IrType::Scalar(DType::I64))
            }
            crate::thir::ThirExprKind::Literal(crate::thir::ThirLiteral::Float(_)) => {
                Some(IrType::Scalar(DType::F64))
            }
            crate::thir::ThirExprKind::Literal(crate::thir::ThirLiteral::Bool(_)) => {
                Some(IrType::Scalar(DType::Bool))
            }
            crate::thir::ThirExprKind::Literal(crate::thir::ThirLiteral::Str(_)) => {
                Some(IrType::Str)
            }
            crate::thir::ThirExprKind::Value { name, .. } => {
                let resolved_name = self.resolve_unqualified_name(name);
                self.scope.get(&resolved_name).map(|(_, ty)| ty.clone())
            }
            crate::thir::ThirExprKind::Tuple(elements) => Some(IrType::Tuple(
                elements
                    .iter()
                    .map(|e| self.infer_thir_expr_type_simple(e))
                    .collect::<Option<_>>()?,
            )),
            crate::thir::ThirExprKind::Map { entries, .. } => {
                let (k, v) = entries.first()?;
                Some(IrType::Map(
                    Box::new(self.infer_thir_expr_type_simple(k)?),
                    Box::new(self.infer_thir_expr_type_simple(v)?),
                ))
            }
            _ => None,
        }
    }

    /// A monomorphised `base_name` whose fields have the given types (a
    /// field whose type is `None` matches any).
    /// Looks up a struct definition in the current function's local specializations first,
    /// falling back to module-wide struct definitions.
    fn lookup_struct_def(&self, name: &str) -> Option<&Vec<(String, IrType)>> {
        self.local_struct_defs
            .get(name)
            .or_else(|| self.module.struct_def(name))
    }

    fn is_generic_struct(&self, name: &str, resolved_base: &str) -> bool {
        self.module.generic_struct_names.contains(name)
            || self.module.generic_struct_names.contains(resolved_base)
            || self.module.generic_struct_asts.contains_key(resolved_base)
            || self.module.generic_struct_asts.contains_key(name)
    }

    fn copy_struct_defaults_to_local(
        &mut self,
        mangled_name: &str,
        base_name: &str,
        raw_name: &str,
    ) {
        if self.local_struct_defaults.contains_key(mangled_name) {
            return;
        }
        if let Some(template_defaults) = self
            .module
            .struct_defaults
            .get(base_name)
            .or_else(|| self.module.struct_defaults.get(raw_name))
            .cloned()
        {
            self.local_struct_defaults
                .insert(mangled_name.to_string(), template_defaults);
        }
    }

    fn resolve_struct_lit_header<F>(
        &mut self,
        name: &str,
        infer_fields: F,
        span: Span,
    ) -> Result<(String, Vec<(String, IrType)>), LowerError>
    where
        F: FnOnce(&mut Self) -> Vec<(String, Option<IrType>)>,
    {
        let base_name = resolve_brought_name(name, self.module);
        let mut resolved_name = base_name.clone();
        if let Some(IrType::Struct {
            name: expected_name,
            fields: expected_fields,
        }) = self.wanted().cloned()
        {
            let name_prefix = format!("{name}__");
            let base_prefix = format!("{base_name}__");
            if expected_name.starts_with(&name_prefix) || expected_name.starts_with(&base_prefix) {
                if self.lookup_struct_def(&expected_name).is_none() && !expected_fields.is_empty() {
                    self.local_struct_defs
                        .insert(expected_name.clone(), expected_fields.to_vec());
                    self.copy_struct_defaults_to_local(&expected_name, &base_name, name);
                }
                resolved_name = expected_name;
            }
        }
        if self.lookup_struct_def(&resolved_name).is_none() {
            let mut found = false;
            if let Some(IrType::Struct {
                name: expected_name,
                fields: expected_fields,
            }) = self.wanted().cloned()
            {
                if expected_name == name
                    || expected_name == base_name
                    || expected_name.starts_with(&format!("{name}__"))
                    || expected_name.starts_with(&format!("{base_name}__"))
                {
                    if self.lookup_struct_def(&expected_name).is_none()
                        && !expected_fields.is_empty()
                    {
                        self.local_struct_defs
                            .insert(expected_name.clone(), expected_fields.to_vec());
                        self.copy_struct_defaults_to_local(&expected_name, &base_name, name);
                    }
                    resolved_name = expected_name;
                    found = true;
                }
            }
            if !found {
                let lowered_fields = infer_fields(self);
                if let Some(matched_name) = self
                    .find_matching_monomorphized_struct(name, &lowered_fields)
                    .or_else(|| {
                        self.find_matching_monomorphized_struct(&base_name, &lowered_fields)
                    })
                {
                    resolved_name = matched_name;
                }
            }
        }

        if resolved_name == base_name {
            let params = self.literal_params(span);
            if let Some(instance) = self.instance_with(&base_name, &params) {
                return Ok(instance);
            }
        }

        let mut struct_fields = self
            .lookup_struct_def(&resolved_name)
            .ok_or_else(|| LowerError::UndefinedVariable {
                name: name.to_string(),
                span,
                suggestion: None,
            })?
            .clone();

        if !self.type_param_subs.is_empty() {
            for (_fname, fty) in &mut struct_fields {
                *fty = resolve_concrete_field(fty, &self.type_param_subs);
            }
        }

        Ok((resolved_name, struct_fields))
    }

    /// What the checker solved of the type parameters of the literal of a
    /// generic record at `span`: `T` is `i64` in `Node { v: 1, kids: list() }`.
    fn literal_params(&self, span: Span) -> HashMap<String, IrType> {
        match self.typeck_hint(span) {
            Some(typeck::Hint::Record(params)) => {
                let known = |(p, h): (String, typeck::Hint)| Some((p, h.known()?));
                params.into_iter().filter_map(known).collect()
            }
            _ => HashMap::new(),
        }
    }

    /// The instance of the generic record `base` with these type parameters,
    /// and its fields; `None` unless every one is given.
    fn instance_with(
        &mut self,
        base: &str,
        params: &HashMap<String, IrType>,
    ) -> Option<(String, Vec<(String, IrType)>)> {
        let template = self.module.generic_struct_asts.get(base)?.clone();
        let (types, hkts, consts) = split_generic_param_names(&template.type_params);
        let mut all = types.iter().chain(&hkts).chain(&consts);
        if !all.all(|p| params.contains_key(p)) {
            return None;
        }
        let field = |f: &crate::parser::ast::AstFieldDef| {
            let ty = resolve_ast_type_with_subs(&f.ty, params, self.module).ok()?;
            Some((f.name.name.clone(), ty))
        };
        let fields: Vec<_> = template.fields.iter().map(field).collect::<Option<_>>()?;
        let mangle = mangle_param_list(&template.type_params, params);
        let name = format!("{base}__{mangle}");
        if self.lookup_struct_def(&name).is_none() {
            self.local_struct_defs.insert(name.clone(), fields.clone());
        }
        self.copy_struct_defaults_to_local(&name, base, base);
        Some((name, fields))
    }

    /// The type a literal of the record `record` asks of the value of
    /// `field`, a `ty`; `None` where that is still to be learned from the
    /// value, `v: T` of a generic record. `params` are the type parameters
    /// learned so far, from the checker and the fields before this one.
    fn wanted_of_field(
        &self,
        record: &str,
        field: &str,
        ty: &IrType,
        params: &HashMap<String, IrType>,
    ) -> Option<IrType> {
        let Some(template) = self.module.generic_struct_asts.get(record) else {
            return Some(ty.clone());
        };
        let declared = &template.fields.iter().find(|f| f.name.name == field)?.ty;
        let (types, hkts, consts) = split_generic_param_names(&template.type_params);
        let mut subs = self.type_param_subs.clone();
        subs.extend(params.clone());
        let mut all = types.iter().chain(&hkts).chain(&consts);
        if !all.all(|p| subs.contains_key(p) || !typeck::ast_mentions(declared, p)) {
            return None;
        }
        resolve_ast_type_with_subs(declared, &subs, self.module).ok()
    }

    /// Learns type parameters of the generic record `record` from a value of
    /// type `ty` given for its field `field`.
    fn learn_params(
        &self,
        record: &str,
        field: &str,
        ty: &IrType,
        params: &mut HashMap<String, IrType>,
    ) {
        let Some(template) = self.module.generic_struct_asts.get(record) else {
            return;
        };
        if let Some(f) = template.fields.iter().find(|f| f.name.name == field) {
            let (types, hkts, consts) = split_generic_param_names(&template.type_params);
            extract_from_ast_type(&f.ty, ty, &types, &hkts, &consts, self.module, params);
        }
    }

    /// The instance that `..other` in a literal of the generic record `name`
    /// makes it, and its fields.
    fn instance_spread(
        &self,
        name: &str,
        spread: Option<&(ValueId, IrType)>,
    ) -> Option<(String, Vec<(String, IrType)>)> {
        let Some((_, IrType::Struct { name: of, fields })) = spread else {
            return None;
        };
        let instance = of.strip_prefix(name)?.starts_with("__");
        (instance && self.module.generic_struct_asts.contains_key(name))
            .then(|| (of.clone(), fields.to_vec()))
    }

    /// Gives the values of a generic record's literal the types its fields
    /// have now that the type parameters are known: `H { xs: ys }` for an
    /// array `ys` and a field `xs: list<T>` kept the array.
    fn fit_generic_fields(
        &mut self,
        fields: &[(String, IrType)],
        values: &mut [ValueId],
        types: &[IrType],
        span: Span,
    ) -> Result<(), LowerError> {
        for ((value, ty), (_, wanted)) in values.iter_mut().zip(types).zip(fields) {
            if matches!(ty, IrType::Array { .. }) && ty != wanted {
                *value = self
                    .coerce_to_trait_object(*value, ty.clone(), wanted, span)?
                    .0;
            }
        }
        Ok(())
    }

    fn finish_generic_struct_lit(
        &mut self,
        name: &str,
        resolved_name: &mut String,
        struct_fields: &mut Vec<(String, IrType)>,
        field_actual_tys: &[IrType],
        has_spread: bool,
    ) {
        let base_name = resolve_brought_name(name, self.module);
        if (*resolved_name != name && *resolved_name != base_name)
            || (has_spread && self.type_param_subs.is_empty())
            || !self.is_generic_struct(name, &base_name)
        {
            return;
        }

        if let Some(tmpl) = self
            .module
            .generic_struct_asts
            .get(&base_name)
            .or_else(|| self.module.generic_struct_asts.get(name))
            .cloned()
        {
            let (type_params, hkt_params, const_params) =
                split_generic_param_names(&tmpl.type_params);
            let mut inferred_subs: HashMap<String, IrType> = HashMap::new();
            for ((field_name, _), actual_ty) in struct_fields.iter().zip(field_actual_tys.iter()) {
                if let Some(fdef) = tmpl.fields.iter().find(|f| f.name.name == *field_name) {
                    extract_from_ast_type(
                        &fdef.ty,
                        actual_ty,
                        &type_params,
                        &hkt_params,
                        &const_params,
                        self.module,
                        &mut inferred_subs,
                    );
                }
            }
            for p in type_params
                .iter()
                .chain(hkt_params.iter())
                .chain(const_params.iter())
            {
                if !inferred_subs.contains_key(p) {
                    if let Some(sub) = self.type_param_subs.get(p) {
                        inferred_subs.insert(p.clone(), sub.clone());
                    }
                }
            }
            if !inferred_subs.is_empty() {
                if let Ok(resolved_fields) = tmpl
                    .fields
                    .iter()
                    .map(|f| {
                        Ok((
                            f.name.name.clone(),
                            resolve_ast_type_with_subs(&f.ty, &inferred_subs, self.module)?,
                        ))
                    })
                    .collect::<Result<Vec<_>, LowerError>>()
                {
                    *struct_fields = resolved_fields;
                } else {
                    for (_, fty) in struct_fields.iter_mut() {
                        *fty = resolve_concrete_field(fty, &inferred_subs);
                    }
                }
                let mangle = mangle_param_list(&tmpl.type_params, &inferred_subs);
                if !mangle.is_empty() {
                    let mangled_base = if *resolved_name == base_name {
                        base_name.as_str()
                    } else {
                        name
                    };
                    *resolved_name = format!("{mangled_base}__{mangle}");
                    self.local_struct_defs
                        .insert(resolved_name.clone(), struct_fields.clone());
                    self.copy_struct_defaults_to_local(resolved_name, &base_name, name);
                }
            }
            return;
        }

        let mut inferred_subs: HashMap<String, IrType> = HashMap::new();
        for ((_, template_ty), actual_ty) in struct_fields.iter().zip(field_actual_tys.iter()) {
            if let IrType::Struct {
                name: pname,
                fields: pfields,
            } = template_ty
            {
                if pfields.is_empty()
                    && self.module.struct_def(pname).is_none()
                    && self.module.enum_def(pname).is_none()
                {
                    inferred_subs
                        .entry(pname.clone())
                        .or_insert_with(|| actual_ty.clone());
                }
            }
        }
        for (k, v) in &self.type_param_subs {
            inferred_subs.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if !inferred_subs.is_empty() {
            for (_, fty) in struct_fields.iter_mut() {
                *fty = resolve_concrete_field(fty, &inferred_subs);
            }
            let mut inf_keys: Vec<&String> = inferred_subs.keys().collect();
            inf_keys.sort();
            let mangle = inf_keys
                .iter()
                .filter_map(|k| inferred_subs.get(*k))
                .map(mangle_ir_type)
                .collect::<Vec<_>>()
                .join("_");
            if !mangle.is_empty() {
                *resolved_name = format!("{resolved_name}__{mangle}");
                self.local_struct_defs
                    .insert(resolved_name.clone(), struct_fields.clone());
                self.copy_struct_defaults_to_local(resolved_name, &base_name, name);
            }
        }
    }

    fn find_matching_monomorphized_struct(
        &self,
        base_name: &str,
        fields: &[(String, Option<IrType>)],
    ) -> Option<String> {
        let prefix = format!("{}__", base_name);
        for (struct_name, struct_fields) in self
            .local_struct_defs
            .iter()
            .chain(self.module.struct_defs.iter())
        {
            if struct_name.starts_with(&prefix) && struct_fields.len() == fields.len() {
                let mut matched = true;
                for (f_name, f_ty) in fields {
                    if let Some((_, def_ty)) = struct_fields.iter().find(|(n, _)| n == f_name) {
                        // One not known matches none: it took the first
                        // instance found.
                        if f_ty.as_ref() != Some(def_ty) {
                            matched = false;
                            break;
                        }
                    } else {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    return Some(struct_name.clone());
                }
            }
        }
        None
    }

    /// Looks up a variable and returns its `ValueId` and type.
    fn lookup(&mut self, ident: &Ident) -> Result<(ValueId, IrType), LowerError> {
        let resolved_name = self.resolve_unqualified_name(&ident.name);
        if let Some(found) = self.load_scope_var(&resolved_name) {
            self.record_read_place(&ident.name, ident.span);
            return Ok(found);
        }
        self.constant(&resolved_name)
            .unwrap_or_else(|| Err(self.unknown_name(&ident.name, ident.span, None)))
    }

    /// The number a literal at `span` writes, in the integer width its context
    /// declares (`val b: u8 = 'A'`, an `i32` argument): the checker solved it.
    /// `-128` is one number: 128 alone is not an `i8`.
    pub(super) fn whole_number(
        &mut self,
        value: i64,
        span: crate::parser::lexer::Span,
    ) -> (ValueId, IrType) {
        let ty = match self.typeck_type(span) {
            Some(IrType::Scalar(d)) if d.is_integer() => IrType::Scalar(d),
            _ => IrType::Scalar(DType::I64),
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstInt {
                result,
                value,
                ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        (result, ty)
    }

    /// The constant with the full name `name`. Function prologues put those
    /// their bodies need in scope; other code (a handler's arm) computes it
    /// here.
    fn constant(&mut self, name: &str) -> Option<Result<(ValueId, IrType), LowerError>> {
        if let Some(found) = self.scope.get(name) {
            return Some(Ok(found.clone()));
        }
        let init = self.const_defs.get(name)?.clone();
        // Its initialiser sees no local.
        let scope = std::mem::take(&mut self.scope);
        let cells = std::mem::take(&mut self.cell_vars);
        let value = self.lower_expr(&init);
        self.scope = scope;
        self.cell_vars = cells;
        Some(value)
    }

    /// Whether code using the names `uses` holds for reads `full`, a constant
    /// of a brought file, by its own name.
    fn reads_brought_constant(&self, full: &str, uses: &dyn Fn(&str) -> bool) -> bool {
        let Some((_, own)) = full.rsplit_once("__") else {
            return false;
        };
        self.const_defs.contains_key(full)
            && uses(own)
            && self.resolve_unqualified_name(own) == full
    }

    /// Unknown and missing fields in `Name { ... }`, reported with fixes:
    /// renaming a misspelt field, or filling in the missing ones.
    #[allow(clippy::too_many_arguments)]
    fn check_struct_literal_fields(
        &self,
        record: &str,
        declared: &[(String, IrType)],
        fields: &[(String, AstExpr)],
        name_spans: &[Span],
        has_spread: bool,
        defaults: Option<&Vec<Option<AstExpr>>>,
        span: Span,
    ) -> Result<(), LowerError> {
        use crate::diagnostics::{Diagnostic, Fix};
        let record = hints::record_name(record);
        let has_default = |i: usize| defaults.and_then(|d| d.get(i)).is_some_and(|d| d.is_some());
        let missing: Vec<(usize, &(String, IrType))> = if has_spread {
            Vec::new()
        } else {
            declared
                .iter()
                .enumerate()
                .filter(|(i, (n, _))| !fields.iter().any(|(f, _)| f == n) && !has_default(*i))
                .collect()
        };
        let field_list = declared
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        if let Some((idx, (unknown, value))) = fields
            .iter()
            .enumerate()
            .find(|(_, (n, _))| !declared.iter().any(|(d, _)| d == n))
        {
            let at = name_spans.get(idx).copied().unwrap_or_else(|| value.span());
            let mut diag = Diagnostic::error(format!("`{record}` has no field `{unknown}`"))
                .with_primary_span(at.start.0, at.end.0, Some("unknown field".into()))
                .with_note(format!("`{record}` has fields: {field_list}"));
            // One field unknown and one missing: almost certainly a misspelling.
            let rename = if missing.len() == 1 {
                Some(missing[0].1 .0.clone())
            } else {
                hints::closest(unknown, missing.iter().map(|(_, (n, _))| n.as_str()))
            };
            if let (Some(to), Some(_)) = (rename, name_spans.get(idx)) {
                diag = diag.with_fix(Fix::replace(
                    format!("rename it to `{to}`"),
                    at.start.0,
                    at.end.0,
                    to,
                ));
            }
            return Err(LowerError::rich("E0113", diag));
        }

        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|(_, (n, _))| format!("`{n}`")).collect();
            let message = if names.len() == 1 {
                format!("missing field {} in `{record}`", names[0])
            } else {
                format!("missing fields {} in `{record}`", names.join(", "))
            };
            let mut diag =
                Diagnostic::error(message).with_primary_span(span.start.0, span.end.0, None);
            let fill: Option<Vec<String>> = missing
                .iter()
                .map(|(_, (n, ty))| hints::placeholder(ty).map(|v| format!("{n}: {v}")))
                .collect();
            if let Some(fill) = fill {
                let text = fill.join(", ");
                let fix = match fields.last() {
                    Some((_, last)) => Fix::insert(
                        format!("add {}", names.join(", ")),
                        last.span().end.0,
                        format!(", {text}"),
                    ),
                    None => Fix::insert(
                        format!("add {}", names.join(", ")),
                        span.end.0.saturating_sub(1),
                        format!(" {text} "),
                    ),
                };
                diag = diag.with_fix(fix);
            }
            return Err(LowerError::rich("E0114", diag));
        }
        Ok(())
    }

    /// Whether the record `ty`, named `concrete`, has an implementation of
    /// `trait_name` that a trait object can dispatch to. Every impl is
    /// registered before function bodies are lowered, except that one for a
    /// generic type is made for `ty` here. A trait with no methods has
    /// nothing to dispatch.
    fn implements_trait(
        &self,
        concrete: &str,
        ty: &IrType,
        trait_name: &str,
    ) -> Result<bool, LowerError> {
        if self
            .module
            .trait_def(trait_name)
            .is_none_or(|methods| methods.is_empty())
        {
            return Ok(true);
        }
        if self
            .module
            .trait_impl_methods()
            .get(trait_name)
            .is_some_and(|impls| impls.iter().any(|(ty, _, _)| ty == concrete))
        {
            return Ok(true);
        }
        instances::implement(trait_name, ty, self.module)
    }

    /// Copy the `len` elements of the array `arr` into a new list, as
    /// `array_to_list(arr)` does. `want` is the list's element type: where it
    /// is a list and the array's element is an array (`list<list<i64>>` from
    /// `[[1, 2], [3, 4]]`), each element is converted too.
    pub(crate) fn array_into_list(
        &mut self,
        arr: ValueId,
        elem_ty: &IrType,
        len: usize,
        want: &IrType,
    ) -> (ValueId, IrType) {
        self.copy_array_to_list(arr, elem_ty, len, want, true)
    }

    /// As `array_into_list`; unless it `takes` the elements, they stay the
    /// array's.
    pub(super) fn copy_array_to_list(
        &mut self,
        arr: ValueId,
        elem_ty: &IrType,
        len: usize,
        want: &IrType,
        takes: bool,
    ) -> (ValueId, IrType) {
        let nested = match (elem_ty, want) {
            (IrType::Array { elem, len }, IrType::List(w)) if array_fits_list(elem, w) => {
                Some(((**elem).clone(), *len, (**w).clone()))
            }
            _ => None,
        };
        let out_elem = match &nested {
            Some((inner, _, w)) => list_ty_for_array(inner, w),
            None => elem_ty.clone(),
        };
        let list_ty = IrType::List(Box::new(out_elem.clone()));
        let list = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ListNew {
                result: list,
                elem_ty: out_elem,
            },
            Some(list_ty.clone()),
        );
        for i in 0..len {
            let idx = self.builder.fresh_value();
            let idx_ty = IrType::Scalar(DType::I64);
            self.builder.push_instr(
                IrInstr::ConstInt {
                    result: idx,
                    value: i as i64,
                    ty: idx_ty.clone(),
                },
                Some(idx_ty),
            );
            let elem = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::ArrayLoad {
                    result: elem,
                    array: arr,
                    index: idx,
                    elem_ty: elem_ty.clone(),
                },
                Some(elem_ty.clone()),
            );
            if takes && self.needs_drop(elem_ty) {
                self.builder.place_meta_mut().taken.insert(elem);
            }
            let value = match &nested {
                Some((inner, inner_len, w)) => {
                    self.copy_array_to_list(elem, inner, *inner_len, w, takes).0
                }
                None => elem,
            };
            self.builder
                .push_instr(IrInstr::ListPush { list, value }, None);
        }
        (list, list_ty)
    }

    /// Give a value stored into a container the container's element type
    /// where an implicit conversion applies: a record into `list<dyn Trait>`,
    /// an array into `list<list<T>>` (#168). Otherwise unchanged.
    pub(crate) fn coerce_to_elem(
        &mut self,
        elem: Option<&IrType>,
        value: ValueId,
        value_ty: IrType,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        match elem {
            Some(e @ IrType::TraitObject { .. }) => {
                self.coerce_to_trait_object(value, value_ty, &e.clone(), span)
            }
            Some(e @ IrType::List(_)) if matches!(value_ty, IrType::Array { .. }) => {
                self.coerce_to_trait_object(value, value_ty, &e.clone(), span)
            }
            _ => Ok((value, value_ty)),
        }
    }

    /// What the checker asks of the array literal at `span`: the element
    /// type each element is converted to (`coerce_to_elem`), where that is
    /// a trait object or a list, and whether the literal is to be a list.
    /// `[Square {..}, Circle {..}]` where a `list<dyn Shape>` is expected,
    /// `[[1], [2, 3]]` for a `list<list<i64>>`, `some([1, 2])` for an
    /// `option<list<i64>>`. Before, the literal was an array of its last
    /// element's type: list operations refused it, a mixed literal was
    /// rejected, and passing one on crashed natively.
    pub(super) fn array_lit_expect(&self, span: Span) -> Option<(Option<IrType>, bool)> {
        fn has_trait_object(t: &IrType) -> bool {
            match t {
                IrType::TraitObject { .. } => true,
                IrType::List(e) => has_trait_object(e),
                IrType::Array { elem, .. } => has_trait_object(elem),
                _ => false,
            }
        }
        let wanted =
            |t: IrType| (has_trait_object(&t) || matches!(t, IrType::List(_))).then_some(t);
        match self.typeck_hint(span)? {
            typeck::Hint::Known(IrType::List(elem)) => Some((wanted(*elem), true)),
            typeck::Hint::List(elem) => Some((elem.known().and_then(wanted), true)),
            typeck::Hint::Known(IrType::Array { elem, .. }) => {
                wanted(*elem).map(|e| (Some(e), false))
            }
            typeck::Hint::Array(elem, _) => elem.known().and_then(wanted).map(|e| (Some(e), false)),
            _ => None,
        }
    }

    /// At a call of a generic function, copy an array argument whose
    /// parameter is a list once `subs` is applied (`first([1, 2])` for
    /// `first[T](xs: list<T>)`) into a list (#168), and make a record a trait
    /// object where another argument makes `T` one.
    pub(crate) fn coerce_generic_args(
        &mut self,
        generic_fn: &crate::parser::ast::AstFunction,
        subs: &HashMap<String, IrType>,
        arg_vals: &mut [ValueId],
        arg_tys: &mut [IrType],
        span: Span,
    ) -> Result<(), LowerError> {
        for (i, p) in generic_fn.params.iter().enumerate() {
            if i >= arg_vals.len()
                || !matches!(arg_tys[i], IrType::Array { .. } | IrType::Struct { .. })
            {
                continue;
            }
            let Ok(want) = resolve_ast_type_with_subs(&p.ty, subs, self.module) else {
                continue;
            };
            let (v, t) = self.coerce_to_elem(Some(&want), arg_vals[i], arg_tys[i].clone(), span)?;
            arg_vals[i] = v;
            arg_tys[i] = t;
        }
        Ok(())
    }

    /// Give `value` the representation `expected` asks for where the two
    /// differ by an implicit conversion; otherwise pass it through unchanged.
    /// Used wherever the program states the type (a parameter, a declared
    /// result, an annotated binding, a record field). The span is used only
    /// for error reporting.
    ///
    /// - a concrete struct where `dyn Trait` is expected gets a
    ///   `MakeTraitObject`;
    /// - an array where `list<T>` is expected, with the same element type,
    ///   is copied into a list (nested arrays where nested lists are
    ///   expected too). The checker accepts `val xs: list<i64> =
    ///   [1, 2]` and `f([1, 2])` for a `list<i64>` parameter, but the array
    ///   was passed on as it was, so list operations read it as a list and
    ///   crashed natively or failed interpreted (known-issues #168).
    fn coerce_to_trait_object(
        &mut self,
        value: ValueId,
        ty: IrType,
        expected: &IrType,
        span: crate::parser::lexer::Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        if let (IrType::Array { elem, len }, IrType::List(want)) = (&ty, expected) {
            if array_fits_list(elem, want) {
                let (elem, len, want) = ((**elem).clone(), *len, (**want).clone());
                return Ok(self.array_into_list(value, &elem, len, &want));
            }
        }
        if let IrType::TraitObject {
            name,
            methods: exp_methods,
        } = expected
        {
            // Already a matching trait object: no-op.
            if let IrType::TraitObject {
                name: existing_name,
                ..
            } = &ty
            {
                if existing_name == name {
                    return Ok((value, ty));
                }
            }
            if let IrType::Struct { name: concrete, .. } = &ty {
                if !self.implements_trait(concrete, &ty, name)? {
                    let concrete = hints::type_name(&ty);
                    return Err(LowerError::Rejected {
                        detail: format!(
                            "'{concrete}' does not implement trait '{name}', so it cannot be used as dyn {name}; add `impl {name} for {concrete}`"
                        ),
                        span,
                    });
                }
                let obj_val = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MakeTraitObject {
                        result: obj_val,
                        value,
                        target_trait: name.clone(),
                        concrete_ty: concrete.clone(),
                        result_ty: expected.clone(),
                    },
                    Some(expected.clone()),
                );
                return Ok((
                    obj_val,
                    IrType::TraitObject {
                        name: name.clone(),
                        methods: exp_methods.clone(),
                    },
                ));
            } else {
                return Err(LowerError::rich(
                    "E0129",
                    crate::diagnostics::Diagnostic::error(format!(
                        "`{0}` does not implement `{1}`, so it cannot be used as `dyn {1}`",
                        hints::type_name(&ty),
                        name
                    ))
                    .with_primary_span((span).start.0, (span).end.0, None),
                ));
            }
        }
        Ok((value, ty))
    }

    /// The operands of an operator on a `grad<T>` where they need converting
    /// first: a comparison is of the values, and a number of another type
    /// becomes a `T`.
    fn grad_operands(
        &mut self,
        op: AstBinOp,
        lhs: (ValueId, &IrType),
        rhs: (ValueId, &IrType),
    ) -> Option<[(ValueId, IrType); 2]> {
        let ((IrType::Grad(of), _) | (_, IrType::Grad(of))) = (lhs.1, rhs.1) else {
            return None;
        };
        let compared = lower_binop(op).is_comparison();
        let mut changed = false;
        let mut one = |(v, ty): (ValueId, &IrType)| {
            let to = (**of).clone();
            let result = self.builder.fresh_value();
            let instr = match ty {
                IrType::Grad(inner) if compared => IrInstr::GradValue {
                    result,
                    operand: v,
                    ty: (**inner).clone(),
                },
                IrType::Scalar(d) if *d != DType::Bool && *ty != to => IrInstr::Cast {
                    result,
                    operand: v,
                    from_ty: ty.clone(),
                    to_ty: to.clone(),
                },
                _ => return (v, ty.clone()),
            };
            changed = true;
            self.builder.push_instr(instr, Some(to.clone()));
            (result, to)
        };
        let both = [one(lhs), one(rhs)];
        changed.then_some(both)
    }

    fn lower_binop_expr(
        &mut self,
        op: AstBinOp,
        lhs_val: ValueId,
        lhs_ty: IrType,
        rhs_val: ValueId,
        rhs_ty: IrType,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        errors::sparse_operands(op, &lhs_ty, &rhs_ty, span)?;
        if let Some([l, r]) = self.grad_operands(op, (lhs_val, &lhs_ty), (rhs_val, &rhs_ty)) {
            return self.lower_binop_expr(op, l.0, l.1, r.0, r.1, span);
        }
        if let (IrType::List(_), AstBinOp::Add) = (&lhs_ty, op) {
            if lhs_ty == rhs_ty {
                let result = self.builder.fresh_value();
                let (lhs, rhs) = (lhs_val, rhs_val);
                self.builder.push_instr(
                    IrInstr::ListConcat { result, lhs, rhs },
                    Some(lhs_ty.clone()),
                );
                return Ok((result, lhs_ty));
            }
        }
        if lhs_ty == IrType::Str && rhs_ty == IrType::Str && matches!(op, AstBinOp::Add) {
            let result = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::StrConcat {
                    result,
                    lhs: lhs_val,
                    rhs: rhs_val,
                },
                Some(IrType::Str),
            );
            return Ok((result, IrType::Str));
        }

        if lhs_ty == IrType::Str && matches!(op, AstBinOp::Mul) {
            let count_val = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::Cast {
                    result: count_val,
                    operand: rhs_val,
                    from_ty: rhs_ty.clone(),
                    to_ty: IrType::Scalar(DType::I64),
                },
                Some(IrType::Scalar(DType::I64)),
            );
            let result = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::StrRepeat {
                    result,
                    operand: lhs_val,
                    count: count_val,
                },
                Some(IrType::Str),
            );
            return Ok((result, IrType::Str));
        }

        if rhs_ty == IrType::Str && matches!(op, AstBinOp::Mul) {
            let count_val = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::Cast {
                    result: count_val,
                    operand: lhs_val,
                    from_ty: lhs_ty.clone(),
                    to_ty: IrType::Scalar(DType::I64),
                },
                Some(IrType::Scalar(DType::I64)),
            );
            let result = self.builder.fresh_value();
            self.builder.push_instr(
                IrInstr::StrRepeat {
                    result,
                    operand: rhs_val,
                    count: count_val,
                },
                Some(IrType::Str),
            );
            return Ok((result, IrType::Str));
        }

        // Auto-promote f32 <-> f64
        let (lhs_val2, rhs_val2, lhs_ty2) = match (&lhs_ty, &rhs_ty) {
            (IrType::Scalar(DType::F32), IrType::Scalar(DType::F64)) => {
                let cast = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Cast {
                        result: cast,
                        operand: lhs_val,
                        from_ty: lhs_ty.clone(),
                        to_ty: IrType::Scalar(DType::F64),
                    },
                    Some(IrType::Scalar(DType::F64)),
                );
                (cast, rhs_val, IrType::Scalar(DType::F64))
            }
            (IrType::Scalar(DType::F64), IrType::Scalar(DType::F32)) => {
                let cast = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Cast {
                        result: cast,
                        operand: rhs_val,
                        from_ty: rhs_ty.clone(),
                        to_ty: IrType::Scalar(DType::F64),
                    },
                    Some(IrType::Scalar(DType::F64)),
                );
                (lhs_val, cast, lhs_ty)
            }
            (IrType::Grad(_), IrType::Scalar(_)) => (lhs_val, rhs_val, lhs_ty.clone()),
            (IrType::Scalar(_), IrType::Grad(_)) => (lhs_val, rhs_val, rhs_ty.clone()),
            (IrType::Sparse(_), IrType::Scalar(_)) if matches!(op, AstBinOp::Mul) => {
                (lhs_val, rhs_val, lhs_ty.clone())
            }
            (IrType::Scalar(_), IrType::Sparse(_)) if matches!(op, AstBinOp::Mul) => {
                (lhs_val, rhs_val, rhs_ty.clone())
            }
            _ => {
                if lhs_ty != rhs_ty {
                    return Err(binop_mismatch(
                        op,
                        &AstExpr::Ident(Ident {
                            name: String::new(),
                            span,
                        }),
                        &lhs_ty,
                        &AstExpr::Ident(Ident {
                            name: String::new(),
                            span,
                        }),
                        &rhs_ty,
                        span,
                    ));
                }
                (lhs_val, rhs_val, lhs_ty)
            }
        };
        let lhs_val = lhs_val2;
        let rhs_val = rhs_val2;
        let lhs_ty = lhs_ty2;

        // Phase 86: operator overloading for struct types.
        if let IrType::Struct { .. } = &lhs_ty {
            let trait_method = op_trait_method(op);
            if let Some((trait_name, method_name)) = trait_method {
                let impls = self.trait_dispatch.get(method_name);
                let method =
                    dotted::trait_method_of(impls, trait_name, &lhs_ty, method_name, self.module);
                if let Some(full) = method {
                    let mangled = instances::instance(&full, &lhs_ty, self.module)?;
                    let ret_ty = self.method_result(&mangled, span)?;
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::Call {
                            result: Some(result),
                            callee: mangled,
                            args: vec![lhs_val, rhs_val],
                            result_ty: Some(ret_ty.clone()),
                        },
                        Some(ret_ty.clone()),
                    );
                    return Ok((result, ret_ty));
                }
            }
        }

        if let Some(ordered) = self.lower_by_less(op, lhs_val, rhs_val, &lhs_ty, span) {
            return Ok((ordered?, IrType::Scalar(DType::Bool)));
        }

        let ir_op = lower_binop(op);
        let result_ty = match op {
            AstBinOp::CmpEq
            | AstBinOp::CmpNe
            | AstBinOp::CmpLt
            | AstBinOp::CmpLe
            | AstBinOp::CmpGt
            | AstBinOp::CmpGe => IrType::Scalar(DType::Bool),
            _ => lhs_ty.clone(),
        };

        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BinOp {
                result,
                op: ir_op,
                lhs: lhs_val,
                rhs: rhs_val,
                ty: result_ty.clone(),
            },
            Some(result_ty.clone()),
        );
        Ok((result, result_ty))
    }

    fn lower_expr(&mut self, expr: &AstExpr) -> Result<(ValueId, IrType), LowerError> {
        let span = expr.span();
        let (val, ty) = self.lower_expr_keep_ref(expr)?;
        Ok(self.auto_deref_if_mut_ref(val, ty, span))
    }

    fn lower_expr_keep_ref(&mut self, expr: &AstExpr) -> Result<(ValueId, IrType), LowerError> {
        let writeback_mark = self.ast_ref_writebacks.len();
        let lowered = self.as_expression(|this| this.lower_expr_keep_ref_inner(expr))?;
        // The call has returned: copy back the fields its arguments lent
        // with `&mut` (#193).
        if matches!(expr, AstExpr::Call { .. } | AstExpr::MethodCall { .. }) {
            self.flush_ast_ref_writebacks(writeback_mark, expr.span())?;
        }
        Ok(lowered)
    }

    fn lower_expr_keep_ref_inner(
        &mut self,
        expr: &AstExpr,
    ) -> Result<(ValueId, IrType), LowerError> {
        // Synthetic marker: an empty block with no statements and no tail is
        // how the THIR lowerer delegates a construct it owns (a call, a loop
        // body, an arms' body, ...). The marker carries its THIR payload in
        // the registry. Real source blocks `{}` carry a source span and are
        // looked up in THIR the usual way.
        if let AstExpr::Block(b) = expr {
            if b.stmts.is_empty() && b.tail.is_none() {
                match synth_marker_at(expr.span()) {
                    Some(SynthMarker::Expr(thir)) => {
                        let result =
                            self.same_expression(|this| this.try_lower_thir_expr_keep_ref(&thir));
                        let result = result.ok_or_else(|| {
                            LowerError::rich(
                                "E0902",
                                crate::diagnostics::Diagnostic::error(
                                    "internal compiler error: unmigratable THIR expr".to_string(),
                                )
                                .with_code("E0902"),
                            )
                        })?;
                        let lowered = result?;
                        self.builder.note_value_span(lowered.0, expr.span().start.0);
                        return Ok(lowered);
                    }
                    Some(SynthMarker::Block(tb)) => {
                        let lowered = self.lower_thir_block_with_keep_ref(&tb, true)?;
                        self.builder.note_value_span(lowered.0, expr.span().start.0);
                        return Ok(lowered);
                    }
                    Some(SynthMarker::Default(e)) => return self.lower_default(&e),
                    None => {
                        // A real source block, or a real empty statement block:
                        // route through THIR the normal way.
                        let span = expr.span();
                        if !(span.start.0 == SYNTH_MARK || span.end.0 == SYNTH_MARK)
                            && crate::thir::is_source_span(span)
                        {
                            if let Some(thir) = crate::thir::expr_at(span) {
                                let result = self.same_expression(|this| {
                                    this.try_lower_thir_expr_keep_ref(&thir)
                                });
                                if let Some(result) = result {
                                    let lowered = result?;
                                    self.builder.note_value_span(lowered.0, span.start.0);
                                    return Ok(lowered);
                                }
                            } else if let Some(tb) = crate::thir::block_at(span) {
                                let lowered = self.lower_thir_block_with_keep_ref(&tb, true)?;
                                self.builder.note_value_span(lowered.0, span.start.0);
                                return Ok(lowered);
                            }
                        }
                    }
                }
            }
        }
        // THIR body-walk slice: when THIR has a node for this source span,
        // try to lower it structurally. Migrated forms return Some; unmigrated
        // forms return None and fall through to the AST path below. A migrated
        // form that errors does not fall back -- the error is real.
        if !IN_THIR_LOWER.with(|c| c.get()) {
            let span = expr.span();
            if !(span.start.0 == 0 && span.end.0 == 0) && crate::thir::is_source_span(span) {
                if let Some(thir) = crate::thir::expr_at(span) {
                    if thir_matches_ast(&thir, expr) {
                        let result =
                            self.same_expression(|this| this.try_lower_thir_expr_keep_ref(&thir));
                        if let Some(result) = result {
                            let lowered = result?;
                            self.builder.note_value_span(lowered.0, span.start.0);
                            return Ok(lowered);
                        }
                    }
                }
            }
        }
        let lowered = self.lower_expr_inner(expr)?;
        // Every value remembers the innermost expression that produced it, so
        // a type error found later, on the IR, can point at that expression.
        // Statement spans alone left a function's tail value, and every value
        // after a statement's first instruction, without a position.
        self.builder.note_value_span(lowered.0, expr.span().start.0);
        Ok(lowered)
    }

    fn lower_expr_inner(&mut self, expr: &AstExpr) -> Result<(ValueId, IrType), LowerError> {
        match expr {
            AstExpr::Ident(ident) => {
                // Special built-in identifiers
                if ident.name == "none" {
                    let elem = match self.wanted() {
                        Some(IrType::Option(e)) => Some((**e).clone()),
                        _ => self.typeck_hint(ident.span).and_then(|h| h.part(0)),
                    };
                    let elem = elem.ok_or_else(|| {
                        self.undetermined(ident.span, "what this `none` would hold")
                    })?;
                    let result_ty = IrType::Option(Box::new(elem));
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::MakeNone {
                            result,
                            result_ty: result_ty.clone(),
                        },
                        Some(result_ty.clone()),
                    );
                    return Ok((result, result_ty));
                }
                let resolved_name = self.resolve_unqualified_name(&ident.name);
                // Program state, unless a local shadows it.
                if !self.scope.contains_key(&resolved_name) {
                    if let Some((_, ty)) = self.module.state_slot(&ident.name) {
                        let ty = ty.clone();
                        return Ok(self.state_get(&ident.name, ty));
                    }
                }
                // If the ident is not in scope, check if it's a named function —
                // create a first-class function reference via MakeClosure.
                if !self.scope.contains_key(&resolved_name) {
                    // Source functions used as values need the same closure
                    // ABI as lambdas when they cross a parameter/record boundary.
                    // A raw function pointer cannot accept the hidden env argument.
                    if let Some(function) = declaration_of(&resolved_name) {
                        let params: Vec<crate::parser::ast::AstParam> = function
                            .params
                            .iter()
                            .enumerate()
                            .map(|(index, parameter)| crate::parser::ast::AstParam {
                                name: Ident {
                                    name: format!("__fnref_arg_{index}"),
                                    span: ident.span,
                                },
                                ty: parameter.ty.clone(),
                                default: None,
                            })
                            .collect();
                        let body = AstExpr::Call {
                            callee: Ident {
                                name: resolved_name.clone(),
                                span: ident.span,
                            },
                            args: params
                                .iter()
                                .map(|parameter| AstExpr::Ident(parameter.name.clone()))
                                .collect(),
                            named_args: vec![],
                            span: ident.span,
                        };
                        return self.lower_lambda(&params, &body, ident.span);
                    }
                    if let Some(ret_ty) = self.fn_sigs.get(&resolved_name).cloned() {
                        let fn_ty = IrType::Fn {
                            params: vec![], // param types not tracked in fn_sigs
                            ret: Box::new(ret_ty.clone()),
                        };
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::MakeClosure {
                                result,
                                fn_name: resolved_name,
                                captures: vec![],
                                result_ty: fn_ty.clone(),
                            },
                            Some(fn_ty.clone()),
                        );
                        return Ok((result, fn_ty));
                    }
                }
                self.lookup(ident)
            }

            AstExpr::FloatLit { value, span } => {
                let result = self.builder.fresh_value();
                // `f32` when the context declares it, as for integer widths.
                let ty = match self.typeck_type(*span) {
                    Some(IrType::Scalar(DType::F32)) => IrType::Scalar(DType::F32),
                    _ => IrType::Scalar(DType::F64),
                };
                self.builder.push_instr(
                    IrInstr::ConstFloat {
                        result,
                        value: *value,
                        ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                Ok((result, ty))
            }

            AstExpr::IntLit { value, span } => Ok(self.whole_number(*value, *span)),

            AstExpr::BoolLit { value, .. } => {
                let result = self.builder.fresh_value();
                let ty = IrType::Scalar(DType::Bool);
                self.builder.push_instr(
                    IrInstr::ConstBool {
                        result,
                        value: *value,
                    },
                    Some(ty.clone()),
                );
                Ok((result, ty))
            }

            // String literals are emitted as ConstStr instructions.
            AstExpr::StringLit { value, .. } => {
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::ConstStr {
                        result,
                        value: value.clone(),
                    },
                    Some(IrType::Str),
                );
                Ok((result, IrType::Str))
            }

            AstExpr::BinOp { op, lhs, rhs, span } => {
                // Short-circuit logical operators get their own control flow.
                if matches!(op, AstBinOp::And | AstBinOp::Or) {
                    return self.lower_short_circuit(*op, lhs, rhs, *span);
                }

                let (lhs_val, lhs_ty) = self.lower_expr(lhs)?;
                let (rhs_val, rhs_ty) = self.lower_expr(rhs)?;
                let (lhs_ty, rhs_ty) = self.operand_types(lhs_ty, rhs_ty);
                self.lower_binop_expr(*op, lhs_val, lhs_ty, rhs_val, rhs_ty, *span)
            }

            AstExpr::UnaryOp { op, expr, .. } => {
                if let (AstUnaryOp::Neg, AstExpr::IntLit { value, span }) = (op, expr.as_ref()) {
                    if let Some(value) = value.checked_neg() {
                        return Ok(self.whole_number(value, *span));
                    }
                }
                let (val, ty) = self.lower_expr(expr)?;
                let result = self.builder.fresh_value();
                let ir_op = match op {
                    AstUnaryOp::Neg => ScalarUnaryOp::Neg,
                    AstUnaryOp::Not => ScalarUnaryOp::Not,
                };
                self.builder.push_instr(
                    IrInstr::UnaryOp {
                        result,
                        op: ir_op,
                        operand: val,
                        ty: ty.clone(),
                    },
                    Some(ty.clone()),
                );
                Ok((result, ty))
            }

            AstExpr::Call {
                callee,
                args,
                named_args,
                span,
            } => self.lower_call(callee, args, named_args, *span),

            AstExpr::If {
                cond,
                then_block,
                else_block,
                span,
            } => self.lower_if(
                Code::Ast(cond),
                Code::AstBlock(then_block),
                else_block.as_ref().map(Code::AstBlock),
                *span,
                true,
            ),

            AstExpr::Block(block) => {
                if let Some(v) = self.lower_scoped_block_expr(block, true)? {
                    Ok(v)
                } else {
                    // It ends in a statement, or leaves early.
                    Ok(self.emit_unit_value())
                }
            }

            AstExpr::Mask { body, .. } => {
                // Effect mask: lower the body as if it were a normal block.
                if let Some(v) = self.lower_block_with_keep_ref(body, true)? {
                    Ok(v)
                } else {
                    Ok(self.emit_unit_value())
                }
            }

            AstExpr::Index {
                base,
                indices,
                span,
            } => {
                let (base_val, base_ty) = self.lower_expr(base)?;
                // Array or Slice index: arr[i] or slice[i]
                if let IrType::Array { elem, .. } | IrType::Slice { elem, .. } = &base_ty {
                    let elem_ty = (**elem).clone();
                    if indices.len() != 1 {
                        return Err(LowerError::rich(
                            "E0125",
                            crate::diagnostics::Diagnostic::error(
                                "an array or slice takes exactly 1 index".to_string(),
                            )
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                    let (idx_val, _) = self.lower_expr(&indices[0])?;
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::ArrayLoad {
                            result,
                            array: base_val,
                            index: idx_val,
                            elem_ty: elem_ty.clone(),
                        },
                        Some(elem_ty.clone()),
                    );
                    return Ok((result, elem_ty));
                }
                // List index: xs[i], checked like list_get (E0403).
                if let IrType::List(elem) = &base_ty {
                    let elem_ty = (**elem).clone();
                    if indices.len() != 1 {
                        return Err(LowerError::rich(
                            "E0125",
                            crate::diagnostics::Diagnostic::error(
                                "a list takes exactly 1 index".to_string(),
                            )
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                    let (index, _) = self.lower_expr(&indices[0])?;
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::ListGet {
                            result,
                            list: base_val,
                            index,
                            elem_ty: elem_ty.clone(),
                        },
                        Some(elem_ty.clone()),
                    );
                    return Ok((result, elem_ty));
                }
                // Tensor index: tensor[i, j, ...].
                let elem_ty = match &base_ty {
                    IrType::Tensor { dtype, .. } => IrType::Scalar(*dtype),
                    other => return Err(not_indexable(other, *span)),
                };
                let mut idx_vals = Vec::new();
                for idx in indices {
                    let (iv, _) = self.lower_expr(idx)?;
                    idx_vals.push(iv);
                }
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Load {
                        result,
                        tensor: base_val,
                        indices: idx_vals,
                        result_ty: elem_ty.clone(),
                    },
                    Some(elem_ty.clone()),
                );
                Ok((result, elem_ty))
            }

            AstExpr::StructLit {
                name,
                fields,
                field_spans,
                spread,
                span,
            } => {
                let (mut resolved_name, mut struct_fields) = self.resolve_struct_lit_header(
                    name,
                    |this| {
                        fields
                            .iter()
                            .map(|(f_name, f_expr)| {
                                (f_name.clone(), this.infer_ast_expr_type_simple(f_expr))
                            })
                            .collect()
                    },
                    *span,
                )?;

                // If spread is present, evaluate it to get the source struct.
                let spread_val = if let Some(spread_expr) = spread {
                    let (sv, st) = self.lower_expr(spread_expr)?;
                    Some((sv, st))
                } else {
                    None
                };
                let base_name = resolve_brought_name(name, self.module);
                if let Some(of) = self.instance_spread(&base_name, spread_val.as_ref()) {
                    (resolved_name, struct_fields) = of;
                }
                let mut params = self.literal_params(*span);

                // Lower each field expression in declaration order.
                let mut field_vals = Vec::with_capacity(struct_fields.len());
                let mut field_actual_tys = Vec::with_capacity(struct_fields.len());
                // Look up field defaults for this struct (by resolved name).
                let field_defaults = self
                    .local_struct_defaults
                    .get(&resolved_name)
                    .or_else(|| self.module.struct_defaults.get(&resolved_name))
                    .cloned();
                self.check_struct_literal_fields(
                    name,
                    &struct_fields,
                    fields,
                    field_spans,
                    spread.is_some(),
                    field_defaults.as_ref(),
                    *span,
                )?;
                for (field_idx, (field_name, field_ty)) in struct_fields.iter().enumerate() {
                    if let Some(provided) = fields.iter().find(|(n, _)| n == field_name) {
                        let wanted =
                            self.wanted_of_field(&resolved_name, field_name, field_ty, &params);
                        let (val, actual_ty) =
                            self.wanting(wanted.as_ref(), |this| this.lower_expr(&provided.1))?;
                        // A concrete record stored in a `dyn Trait` field
                        // becomes a trait object, as at a `dyn` parameter.
                        let (val, actual_ty) = self.coerce_to_trait_object(
                            val,
                            actual_ty,
                            wanted.as_ref().unwrap_or(field_ty),
                            provided.1.span(),
                        )?;
                        self.learn_params(&resolved_name, field_name, &actual_ty, &mut params);
                        let (val, actual_ty) =
                            self.consume_owned_ast(&provided.1, val, actual_ty)?;
                        let made = matches!(provided.1, AstExpr::ArrayLit { .. })
                            || Self::read_copies(&actual_ty);
                        let val = self.own_array(val, &actual_ty, made);
                        field_vals.push(val);
                        field_actual_tys.push(actual_ty);
                    } else if let Some((spread_val_id, spread_ty)) = &spread_val {
                        // Copy field from spread source struct via GetField.
                        let spread_struct_fields = match spread_ty {
                            IrType::Struct { fields, .. } => fields.clone(),
                            _ => {
                                return Err(LowerError::rich(
                                    "E0124",
                                    crate::diagnostics::Diagnostic::error(
                                        "the value after `..` must be a record of the same type"
                                            .to_string(),
                                    )
                                    .with_primary_span(
                                        span.start.0,
                                        span.end.0,
                                        None,
                                    ),
                                ));
                            }
                        };
                        let field_index =
                            spread_struct_fields
                                .iter()
                                .position(|(n, _)| n == field_name)
                                .ok_or_else(|| {
                                    LowerError::rich(
                                        "E0113",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "the record after `..` has no field `{}`",
                                            field_name
                                        ))
                                        .with_primary_span(span.start.0, span.end.0, None),
                                    )
                                })?;
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::GetField {
                                result,
                                base: *spread_val_id,
                                field_index,
                                result_ty: field_ty.clone(),
                            },
                            Some(field_ty.clone()),
                        );
                        field_vals.push(result);
                        field_actual_tys.push(field_ty.clone());
                    } else if let Some(defaults) = &field_defaults {
                        if let Some(Some(default_expr)) = defaults.get(field_idx) {
                            // Use the default value for this field.
                            let wanted = self
                                .wanted_of_field(&resolved_name, field_name, field_ty, &params)
                                .unwrap_or_else(|| field_ty.clone());
                            let (val, actual_ty) = self
                                .wanting(Some(&wanted), |this| this.lower_default(default_expr))?;
                            let (val, actual_ty) = self.coerce_to_trait_object(
                                val,
                                actual_ty,
                                &wanted,
                                default_expr.span(),
                            )?;
                            field_vals.push(val);
                            field_actual_tys.push(actual_ty);
                        } else {
                            return Err(LowerError::rich(
                                "E0114",
                                crate::diagnostics::Diagnostic::error(format!(
                                    "missing field `{}`",
                                    field_name
                                ))
                                .with_primary_span(
                                    span.start.0,
                                    span.end.0,
                                    None,
                                ),
                            ));
                        }
                    } else {
                        return Err(LowerError::rich(
                            "E0114",
                            crate::diagnostics::Diagnostic::error(format!(
                                "missing field `{}`",
                                field_name
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                }

                // When not inside a monomorphized function, try to infer type params
                // from template fields vs actual field value types. E.g. Box { value: 42 }
                // has template field ("value", Struct{name:"T"}) and actual type Scalar(I64),
                // so we infer T=i64, resolve the fields, and mangle the name to Box__i64.
                self.finish_generic_struct_lit(
                    name,
                    &mut resolved_name,
                    &mut struct_fields,
                    &field_actual_tys,
                    spread_val.is_some(),
                );
                self.fit_generic_fields(&struct_fields, &mut field_vals, &field_actual_tys, *span)?;

                let result_ty = IrType::Struct {
                    name: resolved_name,
                    fields: struct_fields.into(),
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MakeStruct {
                        result,
                        fields: field_vals,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty.clone()),
                );
                Ok((result, result_ty))
            }

            AstExpr::FieldAccess { base, field, span } => {
                // Check if base is a bare identifier naming an enum → variant construction.
                if let AstExpr::Ident(base_ident) = base.as_ref() {
                    // Check if this is a qualified constant lookup
                    if !self.scope.contains_key(&base_ident.name) {
                        let full = format!("{}__{}", resolve_qualifier(&base_ident.name), field);
                        if let Some(value) = self.constant(&full) {
                            return value;
                        }
                        // `lib.twice`: a function of a brought file as a value.
                        if self.is_function(&full) {
                            let name = Ident {
                                name: full,
                                span: *span,
                            };
                            return self.lower_expr(&AstExpr::Ident(name));
                        }
                    }

                    let resolved_enum = self.resolve_unqualified_name(&base_ident.name);
                    if let Some(variants) = self.module.enum_def(&resolved_enum) {
                        let variants = variants.clone();
                        let variant_idx =
                            variants.iter().position(|v| v == field).ok_or_else(|| {
                                LowerError::rich(
                                    "E0122",
                                    crate::diagnostics::Diagnostic::error(format!(
                                        "`{1}` has no variant `{0}`",
                                        field,
                                        hints::own_name(&resolved_enum)
                                    ))
                                    .with_primary_span(
                                        span.start.0,
                                        span.end.0,
                                        None,
                                    ),
                                )
                            })?;
                        let none: &[AstExpr] = &[];
                        return self.make_variant(
                            &resolved_enum,
                            variants,
                            variant_idx,
                            none,
                            &[],
                            *span,
                        );
                    }
                }

                // Check if base is a qualified enum name (e.g. `utils.Shape.Circle`)
                if let Some(enum_name) = get_qualified_enum_name(base.as_ref()) {
                    if let Some(variants) = self.module.enum_def(&enum_name) {
                        let variants = variants.clone();
                        let variant_idx =
                            variants.iter().position(|v| v == field).ok_or_else(|| {
                                LowerError::rich(
                                    "E0122",
                                    crate::diagnostics::Diagnostic::error(format!(
                                        "`{1}` has no variant `{0}`",
                                        field,
                                        hints::own_name(&enum_name)
                                    ))
                                    .with_primary_span(
                                        span.start.0,
                                        span.end.0,
                                        None,
                                    ),
                                )
                            })?;
                        let none: &[AstExpr] = &[];
                        return self.make_variant(
                            &enum_name,
                            variants,
                            variant_idx,
                            none,
                            &[],
                            *span,
                        );
                    }
                }
                // Normal struct field access — also handles grad<T>.value / grad<T>.grad
                let (base_val, base_ty, base_place) = self.resolve_ast_place(base)?;
                // `r.f` where `r: &mut Rec` reads the record it points to (the THIR
                // path does the same).
                let (base_val, base_ty, base_place) = if matches!(base_ty, IrType::MutRef(_)) {
                    let (v, t) = self.auto_deref_if_mut_ref(base_val, base_ty, *span);
                    (v, t, None)
                } else {
                    (base_val, base_ty, base_place)
                };
                // grad<T> pseudo-fields: .value → GradValue, .grad / .tangent → GradTangent
                if let IrType::Grad(inner) = &base_ty {
                    let inner_ty = *inner.clone();
                    let result = self.builder.fresh_value();
                    let (instr, ret_ty) = if field == "value" {
                        (
                            IrInstr::GradValue {
                                result,
                                operand: base_val,
                                ty: inner_ty.clone(),
                            },
                            inner_ty,
                        )
                    } else if field == "grad" || field == "tangent" {
                        (
                            IrInstr::GradTangent {
                                result,
                                operand: base_val,
                                ty: inner_ty.clone(),
                            },
                            inner_ty,
                        )
                    } else {
                        return Err(LowerError::rich(
                            "E0113",
                            crate::diagnostics::Diagnostic::error(format!(
                                "`grad<T>` has no field `{}`: use `.value` or `.grad`",
                                field
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    };
                    self.builder.push_instr(instr, Some(ret_ty.clone()));
                    return Ok((result, ret_ty));
                }
                let struct_fields = match &base_ty {
                    IrType::Struct {
                        name: s_name,
                        fields,
                    } => {
                        if let Some(def_fields) = self.local_struct_defs.get(s_name) {
                            def_fields.clone()
                        } else if let Some(def_fields) = self.module.struct_def(s_name) {
                            def_fields.clone()
                        } else {
                            let resolved = self.resolve_unqualified_name(s_name);
                            if let Some(def_fields) = self.module.struct_def(&resolved) {
                                def_fields.clone()
                            } else {
                                fields.to_vec()
                            }
                        }
                    }
                    _ => {
                        return Err(LowerError::rich(
                            "E0124",
                            crate::diagnostics::Diagnostic::error(format!(
                                "`{}` has no fields: only records do",
                                hints::type_name(&base_ty)
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                };
                // THIR resolved the layout when it built the access. Use that
                // index when it still names the same field; local records and
                // generic bases can make THIR's index absent or stale, so the
                // name lookup remains the authority in those cases.
                let field_index = match crate::thir::field_index(*span) {
                    Some(index)
                        if struct_fields
                            .get(index)
                            .map(|(name, _)| name == field)
                            .unwrap_or(false) =>
                    {
                        index
                    }
                    _ => match struct_fields.iter().position(|(n, _)| n == field) {
                        Some(i) => i,
                        None => {
                            // The field name ends the access: `p.z`.
                            let at = Span::new(
                                span.end.0.saturating_sub(field.len() as u32),
                                span.end.0,
                            );
                            return Err(no_such_field(
                                &hints::type_name(&base_ty),
                                field,
                                &struct_fields,
                                at,
                            ));
                        }
                    },
                };
                let result_ty = struct_fields[field_index].1.clone();
                if let Some((slot, mut projections)) = base_place {
                    projections.push(field_index);
                    self.builder.record_place_event(
                        crate::ir::function::PlaceEventKind::Read { slot, projections },
                        span.start.0,
                        span.end.0,
                    );
                }
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::GetField {
                        result,
                        base: base_val,
                        field_index,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty.clone()),
                );
                Ok((result, result_ty))
            }

            AstExpr::When {
                scrutinee,
                arms,
                span,
            } => {
                let arms: Vec<patterns::Arm> = arms
                    .iter()
                    .map(|arm| patterns::Arm {
                        pattern: &arm.pattern,
                        guard: arm.guard.as_deref().map(Code::Ast),
                        body: Code::Ast(&arm.body),
                        span: arm.pattern_span,
                    })
                    .collect();
                self.lower_when(Code::Ast(scrutinee), &arms, *span, true)
            }

            AstExpr::Tuple { elements, span } => {
                let mut elem_vals = Vec::with_capacity(elements.len());
                let mut elem_tys = Vec::with_capacity(elements.len());
                let mut shared = None;
                let wanted = self.take_wanted();
                for (i, e) in elements.iter().enumerate() {
                    // The parts of a payload matched together: what is
                    // borrowed stays borrowed in the tuple.
                    let (v, t) = if Self::is_payload_name(Self::ast_place_root_name(e)) {
                        let (v, t) = self.lower_expr(e)?;
                        shared =
                            shared.or_else(|| self.builder.shared_ref_name(v).map(str::to_owned));
                        (v, t)
                    } else {
                        let wanted = wanted.clone().and_then(|ty| part_type(ty, Some(i)));
                        self.lower_assigned(e, wanted.as_ref())?
                    };
                    elem_vals.push(v);
                    elem_tys.push(t);
                }
                let result_ty = if elem_tys.is_empty() {
                    types::unit_type()
                } else {
                    IrType::Tuple(elem_tys)
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MakeTuple {
                        result,
                        elements: elem_vals,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty.clone()),
                );
                let _ = span;
                if let Some(root) = shared {
                    self.builder.mark_shared_ref(result, &root);
                }
                Ok((result, result_ty))
            }

            AstExpr::TupleIndex { base, index, span } => {
                let (base_val, base_ty, base_place) = self.resolve_ast_place(base)?;
                let (base_val, base_ty) = self.held_in_ref(base_val, base_ty, *index, *span);
                if let Some(part) = self.read_payload(base_val, &base_ty, *index, *span) {
                    return Ok(part);
                }
                if let Some((slot, mut projections)) = base_place {
                    projections.push(*index);
                    self.builder.record_place_event(
                        crate::ir::function::PlaceEventKind::Read { slot, projections },
                        span.start.0,
                        span.end.0,
                    );
                }
                let elem_types = match &base_ty {
                    IrType::Tuple(elems) => elems.clone(),
                    _ => {
                        return Err(LowerError::rich(
                            "E0124",
                            crate::diagnostics::Diagnostic::error(format!(
                                "`.N` takes an element of a tuple, but this is `{}`",
                                hints::type_name(&base_ty)
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                };
                if *index >= elem_types.len() {
                    return Err(LowerError::rich(
                        "E0125",
                        crate::diagnostics::Diagnostic::error(format!(
                            "tuple index {} is out of range: the tuple has {} elements",
                            index,
                            elem_types.len()
                        ))
                        .with_primary_span(span.start.0, span.end.0, None),
                    ));
                }
                let result_ty = elem_types[*index].clone();
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::GetElement {
                        result,
                        base: base_val,
                        index: *index,
                        result_ty: result_ty.clone(),
                    },
                    Some(result_ty.clone()),
                );
                Ok((result, result_ty))
            }

            AstExpr::Lambda { params, body, span } => self.lower_lambda(params, body, *span),

            AstExpr::ArrayLit { elems, span } => {
                if elems.is_empty() {
                    return Err(LowerError::rich("E0103", crate::diagnostics::Diagnostic::error("an empty array literal `[]` is not supported: use `list()` with a type annotation, e.g. `val xs: list<i64> = list()`".to_string()).with_primary_span(span.start.0, span.end.0, None)));
                }
                let (want, as_list) = self.array_lit_expect(*span).unwrap_or((None, false));
                let mut elem_vals = Vec::with_capacity(elems.len());
                let mut elem_tys = Vec::with_capacity(elems.len());
                for e in elems {
                    let (v, ty) = self.lower_expr(e)?;
                    let (v, ty) = match &want {
                        Some(w) => self.coerce_to_elem(Some(w), v, ty, e.span())?,
                        None => (v, ty),
                    };
                    elem_vals.push(v);
                    elem_tys.push(ty);
                }
                let elem_ty = match want {
                    Some(w) => w,
                    None => elem_tys
                        .pop()
                        .expect("the literal is not empty: checked above"),
                };
                let size = elem_vals.len();
                let result_ty = IrType::Array {
                    elem: Box::new(elem_ty.clone()),
                    len: size,
                };
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::AllocArray {
                        result,
                        elem_ty: elem_ty.clone(),
                        size,
                        init: elem_vals,
                    },
                    Some(result_ty.clone()),
                );
                // A list is asked for: copied into one at once, as a `list`
                // annotation on the binding would.
                if as_list {
                    return Ok(self.array_into_list(result, &elem_ty, size, &elem_ty));
                }
                Ok((result, result_ty))
            }

            AstExpr::Cast { expr, ty, span } => {
                let (operand_val, from_ty) = self.lower_expr(expr)?;
                let to_ty = lower_type(ty)?;
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::Cast {
                        result,
                        operand: operand_val,
                        from_ty: from_ty.clone(),
                        to_ty: to_ty.clone(),
                    },
                    Some(to_ty.clone()),
                );
                let _ = span;
                Ok((result, to_ty))
            }

            // await expr: expect a channel and recv its value
            AstExpr::Await { expr, span } => {
                let (val, ty) = self.lower_expr(expr)?;
                match ty {
                    // Awaiting a task: inside an `async def` this suspends the
                    // running task (lowered to a state machine by
                    // `pass::async_lower`); elsewhere it runs this thread's
                    // executor until the task is done.
                    IrType::Task(elem) => {
                        let elem_ty = (*elem).clone();
                        let name = if self.async_task.is_some() {
                            "async_await"
                        } else {
                            "async_block_on"
                        };
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result,
                                name: name.to_owned(),
                                args: vec![val],
                                result_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Ok((result, elem_ty))
                    }
                    // Awaiting a channel inside an `async def` receives without
                    // blocking the thread: other tasks run until a value arrives.
                    IrType::Chan(elem) if self.async_task.is_some() => {
                        let elem_ty = (*elem).clone();
                        let receive = self.builder.fresh_value();
                        let receive_ty = IrType::Task(Box::new(elem_ty.clone()));
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result: receive,
                                name: "async_recv".to_owned(),
                                args: vec![val],
                                result_ty: receive_ty.clone(),
                            },
                            Some(receive_ty),
                        );
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::BuiltinCall {
                                result,
                                name: "async_await".to_owned(),
                                args: vec![receive],
                                result_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Ok((result, elem_ty))
                    }
                    IrType::Chan(elem) => {
                        let elem_ty = (*elem).clone();
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::ChanRecv {
                                result,
                                chan: val,
                                elem_ty: elem_ty.clone(),
                            },
                            Some(elem_ty.clone()),
                        );
                        Ok((result, elem_ty))
                    }
                    other => Err(LowerError::TypeMismatch {
                        expected: "task<T> or chan<T>".to_owned(),
                        found: format!("{}", other),
                        span: *span,
                    }),
                }
            }

            AstExpr::Try { expr, span } => {
                let (val, ty) = self.lower_expr(expr)?;
                self.lower_question_mark(val, ty, *span)
            }

            AstExpr::MethodCall {
                base,
                method,
                args,
                names,
                span,
            } => {
                let base = base.as_ref();
                if let Some(called) = self.call_by_path(base, method, args, names, *span)? {
                    return Ok(called);
                }
                let (base_val, base_ty) = self.lower_expr(base)?;
                let (base_val, base_ty) = self.list_to_read(base_val, base_ty, method);
                judge_method_of(&base_ty, method, args, names, *span)?;

                // List functional method dispatch.
                if let IrType::List(inner_elem_ty) = &base_ty.clone() {
                    let elem_ty = *inner_elem_ty.clone();
                    match method.as_str() {
                        "map" => return self.lower_list_map(base_val, elem_ty, args, *span),
                        "filter" => return self.lower_list_filter(base_val, elem_ty, args, *span),
                        "fold" => return self.lower_list_fold(base_val, elem_ty, args, *span),
                        "any" => return self.lower_list_any(base_val, elem_ty, args, *span),
                        "all" => return self.lower_list_all(base_val, elem_ty, args, *span),
                        "len" => {
                            // lst.len() → ListLen
                            let result = self.builder.fresh_value();
                            let ty = IrType::Scalar(DType::I64);
                            self.builder.push_instr(
                                IrInstr::ListLen {
                                    result,
                                    list: base_val,
                                },
                                Some(ty.clone()),
                            );
                            return Ok((result, ty));
                        }
                        "push" => {
                            // lst.push(v) → list_push(lst, v) → returns unit
                            let (v, _) =
                                self.argument(&args[0], method, 0, Some(&elem_ty), false)?;
                            self.builder.push_instr(
                                IrInstr::ListPush {
                                    list: base_val,
                                    value: v,
                                },
                                None,
                            );
                            // Return a dummy i64 zero as unit value
                            let zero = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ConstInt {
                                    result: zero,
                                    value: 0,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            return Ok((zero, IrType::Scalar(DType::I64)));
                        }
                        "pop" => {
                            // lst.pop() → list_pop(lst) → returns elem
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ListPop {
                                    result,
                                    list: base_val,
                                    elem_ty: elem_ty.clone(),
                                },
                                Some(elem_ty.clone()),
                            );
                            return Ok((result, elem_ty));
                        }
                        "get" => {
                            // lst.get(i) → list_get(lst, i) → returns elem
                            let (idx, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ListGet {
                                    result,
                                    list: base_val,
                                    index: idx,
                                    elem_ty: elem_ty.clone(),
                                },
                                Some(elem_ty.clone()),
                            );
                            return Ok((result, elem_ty));
                        }
                        "set" => {
                            // lst.set(i, v) → list_set(lst, i, v) → returns unit
                            let (idx, _) = self.lower_expr(&args[0])?;
                            let (v, _) =
                                self.argument(&args[1], method, 1, Some(&elem_ty), false)?;
                            self.builder.push_instr(
                                IrInstr::ListSet {
                                    list: base_val,
                                    index: idx,
                                    value: v,
                                },
                                None,
                            );
                            // Return a dummy i64 zero as unit value
                            let zero = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ConstInt {
                                    result: zero,
                                    value: 0,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            return Ok((zero, IrType::Scalar(DType::I64)));
                        }
                        _ => {} // fall through to struct method dispatch
                    }
                }

                // Option<T> method dispatch.
                if let IrType::Option(inner_ty) = &base_ty {
                    let inner = (**inner_ty).clone();
                    match method.as_str() {
                        "is_some" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsSome {
                                    result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "is_none" => {
                            let is_some_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsSome {
                                    result: is_some_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::UnaryOp {
                                    result,
                                    op: ScalarUnaryOp::Not,
                                    operand: is_some_result,
                                    ty: IrType::Scalar(DType::Bool),
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "unwrap" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::OptionUnwrap {
                                    result,
                                    operand: base_val,
                                    result_ty: inner.clone(),
                                },
                                Some(inner.clone()),
                            );
                            return Ok((result, inner));
                        }
                        "unwrap_or" => {
                            // opt.unwrap_or(default) → emulate with conditional via call to unwrap_or builtin
                            // Build inline conditional: if is_some(opt) { opt.unwrap() } else { default }
                            let (default_val, _) =
                                self.argument(&args[0], method, 0, Some(&inner), false)?;
                            let is_some_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsSome {
                                    result: is_some_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            let then_bb = self.builder.create_block(Some("unwrap_or_then"));
                            let else_bb = self.builder.create_block(Some("unwrap_or_else"));
                            let merge_bb = self.builder.create_block(Some("unwrap_or_merge"));
                            self.builder.push_instr(
                                IrInstr::CondBr {
                                    cond: is_some_result,
                                    then_block: then_bb,
                                    then_args: vec![],
                                    else_block: else_bb,
                                    else_args: vec![],
                                },
                                None,
                            );
                            // Then branch: opt.unwrap()
                            self.builder.set_current_block(then_bb);
                            let unwrapped = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::OptionUnwrap {
                                    result: unwrapped,
                                    operand: base_val,
                                    result_ty: inner.clone(),
                                },
                                Some(inner.clone()),
                            );
                            let then_result = unwrapped;
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![then_result],
                                },
                                None,
                            );
                            // Else branch: default
                            self.builder.set_current_block(else_bb);
                            let else_result = default_val;
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![else_result],
                                },
                                None,
                            );
                            // Merge: phi
                            let merge_result = self.builder.add_block_param(
                                merge_bb,
                                Some("unwrap_or_res"),
                                inner.clone(),
                            );
                            self.builder.set_current_block(merge_bb);
                            return Ok((merge_result, inner));
                        }
                        "map" => {
                            // opt.map(f) → emulate: if is_some(opt) { some(f(opt.unwrap())) } else { none() }
                            let (f_val, f_ty) = self.lower_expr(&args[0])?;
                            // The function's return type.
                            let ret_ty = match &f_ty {
                                IrType::Fn { ret, .. } => (**ret).clone(),
                                other => {
                                    return Err(LowerError::TypeMismatch {
                                        expected: "a function".into(),
                                        found: hints::type_name(other),
                                        span: *span,
                                    })
                                }
                            };
                            let is_some_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsSome {
                                    result: is_some_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            let then_bb = self.builder.create_block(Some("opt_map_then"));
                            let else_bb = self.builder.create_block(Some("opt_map_else"));
                            let merge_bb = self.builder.create_block(Some("opt_map_merge"));
                            self.builder.push_instr(
                                IrInstr::CondBr {
                                    cond: is_some_result,
                                    then_block: then_bb,
                                    then_args: vec![],
                                    else_block: else_bb,
                                    else_args: vec![],
                                },
                                None,
                            );
                            // Then: call f(opt.unwrap())
                            self.builder.set_current_block(then_bb);
                            let unwrapped = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::OptionUnwrap {
                                    result: unwrapped,
                                    operand: base_val,
                                    result_ty: inner.clone(),
                                },
                                Some(inner.clone()),
                            );
                            // Call the closure
                            let call_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::CallClosure {
                                    result: Some(call_result),
                                    closure: f_val,
                                    args: vec![unwrapped],
                                    result_ty: ret_ty.clone(),
                                    pass_env: true,
                                },
                                Some(ret_ty.clone()),
                            );
                            // Wrap in Some(...)
                            let some_result = self.builder.fresh_value();
                            let some_ty = IrType::Option(Box::new(ret_ty.clone()));
                            self.builder.push_instr(
                                IrInstr::MakeSome {
                                    result: some_result,
                                    value: call_result,
                                    result_ty: some_ty.clone(),
                                },
                                Some(some_ty.clone()),
                            );
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![some_result],
                                },
                                None,
                            );
                            // Else: None
                            self.builder.set_current_block(else_bb);
                            let none_result = self.builder.fresh_value();
                            let none_ty = IrType::Option(Box::new(ret_ty.clone()));
                            self.builder.push_instr(
                                IrInstr::MakeNone {
                                    result: none_result,
                                    result_ty: none_ty.clone(),
                                },
                                Some(none_ty.clone()),
                            );
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![none_result],
                                },
                                None,
                            );
                            // Merge
                            let merge_result = self.builder.add_block_param(
                                merge_bb,
                                Some("opt_map_res"),
                                none_ty.clone(),
                            );
                            self.builder.set_current_block(merge_bb);
                            return Ok((merge_result, none_ty));
                        }
                        _ => {} // fall through
                    }
                }

                // Result<T, E> method dispatch.
                if let IrType::ResultType(ok_ty, err_ty) = &base_ty {
                    let ok = (**ok_ty).clone();
                    let err = (**err_ty).clone();
                    match method.as_str() {
                        "is_ok" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsOk {
                                    result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "is_err" => {
                            let is_ok_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsOk {
                                    result: is_ok_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::UnaryOp {
                                    result,
                                    op: ScalarUnaryOp::Not,
                                    operand: is_ok_result,
                                    ty: IrType::Scalar(DType::Bool),
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "unwrap" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ResultUnwrap {
                                    result,
                                    operand: base_val,
                                    result_ty: ok.clone(),
                                },
                                Some(ok.clone()),
                            );
                            return Ok((result, ok));
                        }
                        "unwrap_err" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ResultUnwrapErr {
                                    result,
                                    operand: base_val,
                                    result_ty: err.clone(),
                                },
                                Some(err.clone()),
                            );
                            return Ok((result, err));
                        }
                        "unwrap_or" => {
                            // Build inline conditional: if is_ok(res) { res.unwrap() } else { default }
                            let (default_val, _) =
                                self.argument(&args[0], method, 0, Some(&ok), false)?;
                            let is_ok_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::IsOk {
                                    result: is_ok_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            let then_bb = self.builder.create_block(Some("res_unwrap_or_then"));
                            let else_bb = self.builder.create_block(Some("res_unwrap_or_else"));
                            let merge_bb = self.builder.create_block(Some("res_unwrap_or_merge"));
                            self.builder.push_instr(
                                IrInstr::CondBr {
                                    cond: is_ok_result,
                                    then_block: then_bb,
                                    then_args: vec![],
                                    else_block: else_bb,
                                    else_args: vec![],
                                },
                                None,
                            );
                            // Then branch: res.unwrap()
                            self.builder.set_current_block(then_bb);
                            let unwrapped = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ResultUnwrap {
                                    result: unwrapped,
                                    operand: base_val,
                                    result_ty: ok.clone(),
                                },
                                Some(ok.clone()),
                            );
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![unwrapped],
                                },
                                None,
                            );
                            // Else branch: default
                            self.builder.set_current_block(else_bb);
                            self.builder.push_instr(
                                IrInstr::Br {
                                    target: merge_bb,
                                    args: vec![default_val],
                                },
                                None,
                            );
                            // Merge: phi
                            let merge_result = self.builder.add_block_param(
                                merge_bb,
                                Some("res_unwrap_or_res"),
                                ok.clone(),
                            );
                            self.builder.set_current_block(merge_bb);
                            return Ok((merge_result, ok));
                        }
                        _ => {} // fall through
                    }
                }

                // str method dispatch.
                if matches!(base_ty, IrType::Str) {
                    match method.as_str() {
                        "len" => {
                            let result = self.builder.fresh_value();
                            let ty = IrType::Scalar(DType::I64);
                            self.builder.push_instr(
                                IrInstr::StrLen {
                                    result,
                                    operand: base_val,
                                },
                                Some(ty.clone()),
                            );
                            return Ok((result, ty));
                        }
                        "to_upper" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrToUpper {
                                    result,
                                    operand: base_val,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        "to_lower" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrToLower {
                                    result,
                                    operand: base_val,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        "trim" => {
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrTrim {
                                    result,
                                    operand: base_val,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        "contains" => {
                            let (needle, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrContains {
                                    result,
                                    haystack: base_val,
                                    needle,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "starts_with" => {
                            let (prefix, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrStartsWith {
                                    result,
                                    haystack: base_val,
                                    prefix,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "ends_with" => {
                            let (suffix, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrEndsWith {
                                    result,
                                    haystack: base_val,
                                    suffix,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "index" => {
                            // s.index(i) → StrIndex
                            let (idx, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrIndex {
                                    result,
                                    string: base_val,
                                    index: idx,
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            return Ok((result, IrType::Scalar(DType::I64)));
                        }
                        "slice" => {
                            // s.slice(start, end) → StrSlice
                            let (start, _) = self.lower_expr(&args[0])?;
                            let (end, _) = self.lower_expr(&args[1])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrSlice {
                                    result,
                                    string: base_val,
                                    start,
                                    end,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        "find" => {
                            let (needle, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrFind {
                                    result,
                                    haystack: base_val,
                                    needle,
                                },
                                Some(IrType::Option(Box::new(IrType::Scalar(DType::I64)))),
                            );
                            return Ok((
                                result,
                                IrType::Option(Box::new(IrType::Scalar(DType::I64))),
                            ));
                        }
                        "replace" => {
                            let (old_s, _) = self.lower_expr(&args[0])?;
                            let (new_s, _) = self.lower_expr(&args[1])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrReplace {
                                    result,
                                    string: base_val,
                                    from: old_s,
                                    to: new_s,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        "is_empty" => {
                            let len_result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrLen {
                                    result: len_result,
                                    operand: base_val,
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            let zero = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ConstInt {
                                    result: zero,
                                    value: 0,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::BinOp {
                                    result,
                                    op: BinOp::CmpEq,
                                    lhs: len_result,
                                    rhs: zero,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        "split" => {
                            let (delim, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrSplit {
                                    result,
                                    str_val: base_val,
                                    delim,
                                },
                                Some(IrType::List(Box::new(IrType::Str))),
                            );
                            return Ok((result, IrType::List(Box::new(IrType::Str))));
                        }
                        "repeat" => {
                            let (count, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::StrRepeat {
                                    result,
                                    operand: base_val,
                                    count,
                                },
                                Some(IrType::Str),
                            );
                            return Ok((result, IrType::Str));
                        }
                        _ => {} // fall through
                    }
                }

                // i64/f64 method dispatch: to_str()
                if let IrType::Scalar(_dt) = &base_ty {
                    if method == "to_str" && args.is_empty() {
                        let result = self.builder.fresh_value();
                        self.builder.push_instr(
                            IrInstr::ValueToStr {
                                result,
                                operand: base_val,
                            },
                            Some(IrType::Str),
                        );
                        return Ok((result, IrType::Str));
                    }
                    // Extension methods on scalars — e.g. 21.double()
                    // Try the extension method dispatch below.
                }

                // map<K,V> method dispatch.
                if let IrType::Map(k_ty, v_ty) = &base_ty {
                    let v = (**v_ty).clone();
                    match method.as_str() {
                        "len" => {
                            let result = self.builder.fresh_value();
                            let ty = IrType::Scalar(DType::I64);
                            self.builder.push_instr(
                                IrInstr::MapLen {
                                    result,
                                    map: base_val,
                                },
                                Some(ty.clone()),
                            );
                            return Ok((result, ty));
                        }
                        "get" => {
                            let (k, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            let ret_ty = IrType::Option(Box::new(v.clone()));
                            self.builder.push_instr(
                                IrInstr::MapGet {
                                    result,
                                    map: base_val,
                                    key: k,
                                    val_ty: v.clone(),
                                },
                                Some(ret_ty.clone()),
                            );
                            return Ok((result, ret_ty));
                        }
                        "set" => {
                            let (k, _) = self.argument(&args[0], method, 0, Some(k_ty), false)?;
                            let (v_val, _) = self.argument(&args[1], method, 1, Some(&v), false)?;
                            self.builder.push_instr(
                                IrInstr::MapSet {
                                    map: base_val,
                                    key: k,
                                    value: v_val,
                                },
                                None,
                            );
                            // Return a dummy i64 zero as unit value
                            let zero = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ConstInt {
                                    result: zero,
                                    value: 0,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            return Ok((zero, IrType::Scalar(DType::I64)));
                        }
                        "contains" => {
                            let (k, _) = self.lower_expr(&args[0])?;
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::MapContains {
                                    result,
                                    map: base_val,
                                    key: k,
                                },
                                Some(IrType::Scalar(DType::Bool)),
                            );
                            return Ok((result, IrType::Scalar(DType::Bool)));
                        }
                        _ => {} // fall through
                    }
                }

                // channel<T> method dispatch.
                if let IrType::Chan(inner) = &base_ty {
                    let elem = (**inner).clone();
                    match method.as_str() {
                        "send" => {
                            let (v, v_ty) =
                                self.argument(&args[0], method, 0, Some(&elem), false)?;
                            // Record the concrete element type, exactly as the
                            // `send(ch, v)` builtin does. Without this the
                            // matching `recv` had nothing to look up and fell
                            // back to the channel's declared element type --
                            // `Infer` for an unannotated `channel()` -- leaving
                            // the received value boxed. See #51.
                            self.chan_elem_types
                                .entry(base_val)
                                .or_insert_with(|| v_ty.clone());
                            self.builder.push_instr(
                                IrInstr::ChanSend {
                                    chan: base_val,
                                    value: v,
                                },
                                None,
                            );
                            // Return a dummy i64 zero as unit value
                            let zero = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ConstInt {
                                    result: zero,
                                    value: 0,
                                    ty: IrType::Scalar(DType::I64),
                                },
                                Some(IrType::Scalar(DType::I64)),
                            );
                            return Ok((zero, IrType::Scalar(DType::I64)));
                        }
                        "recv" => {
                            // Prefer the element type recorded when `send` was
                            // called, exactly as the `recv(ch)` builtin does.
                            // Using the channel's *declared* element type meant
                            // an unannotated `channel()` recv'd at `Infer`, so
                            // the result stayed boxed and
                            //
                            //   assert(ch.recv() == 99)
                            //
                            // emitted `icmp eq ptr %v, 99` -- invalid IR --
                            // while `recv(ch) == 99` was fine. Two lowerings of
                            // one operation that had drifted apart. See #51.
                            let elem_ty = self
                                .chan_elem_types
                                .get(&base_val)
                                .cloned()
                                .unwrap_or_else(|| elem.clone());
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::ChanRecv {
                                    result,
                                    chan: base_val,
                                    elem_ty: elem_ty.clone(),
                                },
                                Some(elem_ty.clone()),
                            );
                            return Ok((result, elem_ty));
                        }
                        _ => {} // fall through
                    }
                }

                self.call_on((base, base_val, base_ty), method, args, names, *span)
            }

            AstExpr::Handle {
                expr,
                arms,
                return_ty,
                ..
            } => {
                let arms: Vec<_> = arms.iter().map(handlers::Arm::from).collect();
                self.lower_handle(Code::Ast(expr), &arms, return_ty)
            }

            AstExpr::NullCoal {
                expr,
                default,
                span,
            } => self.lower_null_coal(Code::Ast(expr), Code::Ast(default), *span),

            AstExpr::MapLiteral { entries, span } => {
                // Create empty map, then call map_set for each pair.
                let (key_ty, val_ty) = if let Some(IrType::Map(k, v)) = self.wanted() {
                    (*k.clone(), *v.clone())
                } else {
                    // THIR's key/value slots first, then the checker hint,
                    // then the first entry's type; an empty literal nothing
                    // else types was `map<str, i64>`.
                    let thir_types = crate::thir::map_types(*span);
                    let h = self.typeck_hint(*span);
                    let first = entries.first();
                    let k = thir_types
                        .as_ref()
                        .and_then(|(k, _)| k.clone())
                        .or_else(|| h.as_ref().and_then(|h| h.part(0)))
                        .or_else(|| first.and_then(|(k, _)| self.infer_ast_expr_type_simple(k)))
                        .ok_or_else(|| self.undetermined(*span, "this map's key type"))?;
                    let v = thir_types
                        .as_ref()
                        .and_then(|(_, v)| v.clone())
                        .or_else(|| h.as_ref().and_then(|h| h.part(1)))
                        .or_else(|| first.and_then(|(_, v)| self.infer_ast_expr_type_simple(v)))
                        .ok_or_else(|| self.undetermined(*span, "this map's value type"))?;
                    (k, v)
                };
                let map_ty = IrType::Map(Box::new(key_ty.clone()), Box::new(val_ty.clone()));
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::MapNew {
                        result,
                        key_ty: key_ty.clone(),
                        val_ty: val_ty.clone(),
                    },
                    Some(map_ty.clone()),
                );
                for (k, v) in entries {
                    let (key_id, _) = self.lower_assigned(k, Some(&key_ty))?;
                    let (val_id, _) = self.lower_assigned(v, Some(&val_ty))?;
                    self.builder.push_instr(
                        IrInstr::MapSet {
                            map: result,
                            key: key_id,
                            value: val_id,
                        },
                        None,
                    );
                }
                Ok((result, map_ty))
            }

            AstExpr::Ref { expr, span } => {
                if let Some(name) = crate::lower::rebound::unwrap_mut_borrow_target_ast(expr) {
                    let resolved = self.resolve_unqualified_name(name);
                    if self.cell_vars.contains_key(&resolved) {
                        let (_, _, slot_proj) = self.resolve_ast_place(expr)?;
                        let (loaded, elem_ty) = self
                            .load_scope_var(&resolved)
                            .expect("checked in cell_vars");
                        return Ok(
                            self.emit_borrow_marker(loaded, elem_ty, false, slot_proj, *span)
                        );
                    }
                }
                let (val, ty, slot_proj) = self.resolve_ast_place(expr)?;
                Ok(self.emit_borrow_marker(val, ty, false, slot_proj, *span))
            }
            AstExpr::RefMut { expr, span } => {
                if let Some(name) = crate::lower::rebound::unwrap_mut_borrow_target_ast(expr) {
                    let resolved = self.resolve_unqualified_name(name);
                    let cell = self.cell_vars.get(&resolved).cloned();
                    if let Some((cell_val, elem_ty)) = cell.filter(|(_, ty)| !self.lends_on(ty)) {
                        let (_, _, slot_proj) = self.resolve_ast_place(expr)?;
                        let mut_ref_ty = IrType::MutRef(Box::new(elem_ty));
                        return Ok(
                            self.emit_borrow_marker(cell_val, mut_ref_ty, true, slot_proj, *span)
                        );
                    }
                }
                if let AstExpr::Deref { expr: inner, .. } = expr.as_ref() {
                    let (inner_val, inner_ty) = self.lower_expr_keep_ref(inner)?;
                    if matches!(inner_ty, IrType::MutRef(_)) {
                        return Ok(self.emit_borrow_marker(inner_val, inner_ty, true, None, *span));
                    }
                }
                let expr = self.pin_indices_ast(expr)?;
                let (val, ty, slot_proj) = self.resolve_ast_place(&expr)?;
                if matches!(ty, IrType::Slice { .. } | IrType::MutRef(_)) {
                    return Ok(self.emit_borrow_marker(val, ty, true, slot_proj, *span));
                }
                let val = self.own_array(val, &ty, Self::ast_makes_array(&expr, &ty));
                let cell = self.builder.fresh_value();
                let mut_ref_ty = IrType::MutRef(Box::new(ty.clone()));
                self.builder.push_instr(
                    IrInstr::CellNew {
                        result: cell,
                        init: val,
                        elem_ty: ty.clone(),
                    },
                    Some(mut_ref_ty.clone()),
                );
                // A part of a local: copied back after the call that
                // borrows it (#193).
                let lendable = self.ast_lendable_place(&expr);
                let lent = self.emit_borrow_marker(cell, mut_ref_ty, true, slot_proj, *span);
                if lendable != Lendable::No {
                    self.builder.place_meta_mut().lent.insert(cell);
                    self.ast_ref_writebacks
                        .push((lent.0, cell, ty, expr, lendable));
                }
                Ok(lent)
            }
            AstExpr::Deref { expr, .. } => {
                let (val, ty) = self.lower_expr_keep_ref(expr)?;
                Ok(self.auto_deref_if_mut_ref(val, ty, expr.span()))
            }
            AstExpr::Move { expr, span } => {
                let (val, ty, slot_proj) = self.resolve_ast_place(expr)?;
                Ok(self.emit_move_marker(val, ty, slot_proj, *span))
            }
            AstExpr::Unsafe { body: expr, .. } | AstExpr::Splat { expr, .. } => {
                self.same_expression(|this| this.lower_expr(expr))
            }
            AstExpr::MacroCall { name, .. } => Err(crate::error::LowerError::rich(
                "E0100",
                crate::diagnostics::Diagnostic::error(format!("no macro named `{}`", name.name))
                    .with_primary_span((name.span).start.0, (name.span).end.0, None),
            )),

            AstExpr::TryCatch {
                body,
                catch_param,
                catch_body,
                span,
            } => self.lower_try_catch(Code::Ast(body), catch_param, Code::Ast(catch_body), *span),

            AstExpr::Raise {
                effect_name,
                args,
                span: _,
            } => {
                let mut lowered_args = Vec::new();
                let mut arg_tys = Vec::new();
                for a in args {
                    let (v, ty) = self.lower_expr(a)?;
                    lowered_args.push(v);
                    arg_tys.push(ty);
                }
                let ret_ty = self
                    .module
                    .extern_fns
                    .iter()
                    .find(|ef| ef.name == *effect_name)
                    .map(|ef| ef.ret_ty.clone())
                    .ok_or_else(|| {
                        LowerError::rich(
                            "E0100",
                            crate::diagnostics::Diagnostic::error(format!(
                                "no effect operation `{effect_name}` is declared"
                            ))
                            .with_code("E0100")
                            .with_primary_span(expr.span().start.0, expr.span().end.0, None)
                            .with_help(format!("declare it: `extern def {effect_name}(...) -> T`")),
                        )
                    })?;
                let result = self.builder.fresh_value();
                self.builder.push_instr(
                    IrInstr::CallExtern {
                        result: Some(result),
                        name: effect_name.clone(),
                        args: lowered_args,
                        ret_ty: ret_ty.clone(),
                    },
                    Some(ret_ty.clone()),
                );
                Ok((result, ret_ty))
            }
        }
    }

    /// Lowers a lambda expression using lambda-lifting.
    ///
    /// Finds free variables (scope entries not covered by lambda params),
    /// generates a unique name `__lambda_N`, builds an `IrFunction` with
    /// `(captures..., params...)` parameter list, then emits `MakeClosure`.
    fn lower_lambda(
        &mut self,
        params: &[crate::parser::ast::AstParam],
        body: &AstExpr,
        span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let returns = self.take_wanted_return();
        let counter = self.lambda_counter.get();
        self.lambda_counter.set(counter + 1);
        let fn_name = format!("__lambda_{}", counter);
        note_lambda_owner(&fn_name, self.builder.func_name());

        let own = params.iter().map(|p| p.name.name.as_str()).collect();
        let captures = self.captures_of(Code::Ast(body), &own);

        // Build the lifted function: params = captures + lambda_params.
        let mut lifted_params: Vec<Param> = captures
            .iter()
            .map(|(name, _, ty)| Param {
                name: name.clone(),
                ty: ty.clone(),
            })
            .collect();
        for p in params {
            lifted_params.push(Param {
                name: p.name.name.clone(),
                ty: self.resolve_ty(&p.ty)?,
            });
        }

        // The body decides the return type: lower it, then finish the
        // function with the body's type.
        let temp_builder =
            IrFunctionBuilder::new_return_decided_by_body(&fn_name, lifted_params.clone());
        let mut lambda_lowerer = self.new_sub_lowerer(temp_builder, Code::Ast(body));

        let entry = lambda_lowerer.builder.create_block(Some("entry"));
        lambda_lowerer.builder.set_current_block(entry);

        // Populate the lambda scope with captured + param values.
        for (name, _, ty) in &captures {
            let val = lambda_lowerer
                .builder
                .add_block_param(entry, Some(name), ty.clone());
            lambda_lowerer.bind_copy(name, val, ty.clone());
            if self.is_shared_ref_binding(name) {
                lambda_lowerer.record_shared_binding(name, val);
            }
        }
        for p in params {
            let ty = self.resolve_ty(&p.ty)?;
            let val = lambda_lowerer
                .builder
                .add_block_param(entry, Some(&p.name.name), ty.clone());
            let val = if is_shared_ref_ast_ty(&p.ty) {
                val
            } else {
                lambda_lowerer.own_array(val, &ty, false)
            };
            lambda_lowerer.bind_scope_var(p.name.name.clone(), val, ty.clone());
            lambda_lowerer.own_parameter(&p.name.name, val, &ty, &p.ty);
            if is_shared_ref_ast_ty(&p.ty) {
                lambda_lowerer.record_shared_binding(&p.name.name, val);
            }
        }

        let ret_ty = lambda_lowerer.lower_closure_body(Code::Ast(body), returns)?;
        lambda_lowerer.builder.seal_unterminated_blocks();

        // The body's return type, and the capture count.
        let mut ir_func = lambda_lowerer.builder.build_returning(ret_ty.clone());
        ir_func.capture_count = captures.len();

        // Register the lifted function.
        self.lifted_fns.borrow_mut().push(ir_func);

        // Also register in fn_sigs-equivalent for the current lowering context
        // (no direct mutation possible; closures are called via CallClosure).

        // Emit MakeClosure in the current context.
        let capture_vals: Vec<ValueId> = captures.iter().map(|(_, v, _)| *v).collect();
        let closure_ty = IrType::Fn {
            params: lifted_params.iter().map(|p| p.ty.clone()).collect(),
            ret: Box::new(ret_ty),
        };
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::MakeClosure {
                result,
                fn_name: fn_name.clone(),
                captures: capture_vals,
                result_ty: closure_ty.clone(),
            },
            Some(closure_ty.clone()),
        );
        let _ = span;
        Ok((result, closure_ty))
    }

    /// Try to evaluate a `const def` function at compile time.
    /// Returns `Some(result)` if all arguments are integer/float/bool literals
    /// and the body is a simple expression (arithmetic, if/else, etc.).
    /// Returns `None` if evaluation fails (non-literal args, unsupported body, etc.).
    fn try_eval_const_fn(
        &self,
        func: &crate::parser::ast::AstFunction,
        args: &[AstExpr],
    ) -> Option<i64> {
        // All arguments must be compile-time known literals.
        let mut params: HashMap<String, i64> = HashMap::new();
        for (param, arg) in func.params.iter().zip(args.iter()) {
            let val = match arg {
                AstExpr::IntLit { value, .. } => *value,
                AstExpr::FloatLit { value, .. } => value.to_bits() as i64,
                AstExpr::BoolLit { value, .. } => {
                    if *value {
                        1
                    } else {
                        0
                    }
                }
                _ => return None,
            };
            params.insert(param.name.name.clone(), val);
        }

        self.eval_const_block(&func.body.stmts, &params)
    }

    /// Evaluate a block of statements at compile time, returning the value of
    /// the final expression statement.
    fn eval_const_block(
        &self,
        stmts: &[crate::parser::ast::AstStmt],
        params: &HashMap<String, i64>,
    ) -> Option<i64> {
        let mut locals: HashMap<String, i64> = params.clone();
        for stmt in stmts {
            match stmt {
                crate::parser::ast::AstStmt::Let { name, init, .. } => {
                    let val = self.eval_const_expr(init, &locals)?;
                    locals.insert(name.name.clone(), val);
                }
                crate::parser::ast::AstStmt::Expr(expr) => {
                    return self.eval_const_expr(expr, &locals);
                }
                _ => return None,
            }
        }
        None
    }

    /// Evaluate a simple expression at compile time.
    fn eval_const_expr(&self, expr: &AstExpr, locals: &HashMap<String, i64>) -> Option<i64> {
        match expr {
            AstExpr::IntLit { value, .. } => Some(*value),
            AstExpr::FloatLit { value, .. } => Some(value.to_bits() as i64),
            AstExpr::BoolLit { value, .. } => Some(if *value { 1 } else { 0 }),
            AstExpr::Ident(name) => locals.get(name.name.as_str()).copied(),
            AstExpr::BinOp { op, lhs, rhs, .. } => {
                let l = self.eval_const_expr(lhs, locals)?;
                let r = self.eval_const_expr(rhs, locals)?;
                match op {
                    // Checked: an overflow is not folded, so the call runs
                    // and stops with E0409, as the same code does at run time.
                    crate::parser::ast::AstBinOp::Add => l.checked_add(r),
                    crate::parser::ast::AstBinOp::Sub => l.checked_sub(r),
                    crate::parser::ast::AstBinOp::Mul => l.checked_mul(r),
                    crate::parser::ast::AstBinOp::Div => {
                        if r == 0 {
                            return None;
                        }
                        l.checked_div(r)
                    }
                    crate::parser::ast::AstBinOp::Mod => {
                        if r == 0 {
                            return None;
                        }
                        Some(l.wrapping_rem(r))
                    }
                    crate::parser::ast::AstBinOp::CmpEq => Some(if l == r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::CmpNe => Some(if l != r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::CmpLt => Some(if l < r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::CmpLe => Some(if l <= r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::CmpGt => Some(if l > r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::CmpGe => Some(if l >= r { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::And => Some(if l != 0 && r != 0 { 1 } else { 0 }),
                    crate::parser::ast::AstBinOp::Or => Some(if l != 0 || r != 0 { 1 } else { 0 }),
                }
            }
            AstExpr::UnaryOp { op, expr, .. } => {
                let v = self.eval_const_expr(expr, locals)?;
                match op {
                    crate::parser::ast::AstUnaryOp::Neg => v.checked_neg(),
                    crate::parser::ast::AstUnaryOp::Not => Some(if v == 0 { 1 } else { 0 }),
                }
            }
            AstExpr::If {
                cond,
                then_block,
                else_block,
                ..
            } => {
                let c = self.eval_const_expr(cond, locals)?;
                if c != 0 {
                    self.eval_const_block(&then_block.stmts, locals)
                } else if let Some(eb) = else_block {
                    self.eval_const_block(&eb.stmts, locals)
                } else {
                    None
                }
            }
            AstExpr::Block(block) => {
                let mut block_locals = locals.clone();
                for stmt in &block.stmts {
                    match stmt {
                        crate::parser::ast::AstStmt::Let { name, init, .. } => {
                            let val = self.eval_const_expr(init, &block_locals)?;
                            block_locals.insert(name.name.clone(), val);
                        }
                        _ => return None,
                    }
                }
                if let Some(ref result_expr) = block.tail {
                    self.eval_const_expr(result_expr, &block_locals)
                } else {
                    Some(0)
                }
            }
            _ => None,
        }
    }

    /// Lowers `if cond { then_blk } [else { else_blk }]` to SSA control flow.
    ///
    /// **With else**: Creates three blocks (then / else / merge) with a `CondBr`.
    /// Each branch is lowered independently; the merge block receives the result
    /// via a block parameter.
    ///
    /// **Without else**: Creates two blocks (then / merge). The expression always
    /// evaluates to unit (`i64 0`) — the then branch runs for its side effects.
    ///
    /// If a branch terminates early (e.g. via `return`), no `Br` to merge is
    /// emitted for that branch.
    pub(super) fn expr_is_shared_borrow_ast(expr: &AstExpr) -> bool {
        match expr {
            AstExpr::Ref { .. } => true,
            AstExpr::Block(b) => Self::block_tail_is_shared_borrow_ast(b),
            _ => false,
        }
    }

    pub(super) fn block_tail_is_shared_borrow_ast(blk: &AstBlock) -> bool {
        if blk.stmts.is_empty() && blk.tail.is_none() {
            match synth_marker_at(blk.span) {
                Some(SynthMarker::Block(tb)) => {
                    return Self::block_tail_is_shared_borrow_thir(&tb);
                }
                Some(SynthMarker::Expr(te)) => {
                    return Self::expr_is_shared_borrow_thir(&te);
                }
                Some(SynthMarker::Default(_)) => return false,
                None => {
                    if let Some(tb) = crate::thir::block_at(blk.span) {
                        return Self::block_tail_is_shared_borrow_thir(&tb);
                    }
                }
            }
        }
        blk.tail
            .as_deref()
            .is_some_and(Self::expr_is_shared_borrow_ast)
    }

    pub(super) fn expr_is_shared_borrow_thir(expr: &crate::thir::ThirExpr) -> bool {
        match &expr.kind {
            crate::thir::ThirExprKind::Ref(_) => true,
            crate::thir::ThirExprKind::Block(b) => Self::block_tail_is_shared_borrow_thir(b),
            _ => false,
        }
    }

    pub(super) fn block_tail_is_shared_borrow_thir(blk: &crate::thir::ThirBlock) -> bool {
        blk.tail
            .as_deref()
            .is_some_and(Self::expr_is_shared_borrow_thir)
    }

    /// The return type registered for the function `name`, which dispatch
    /// has just chosen: one missing is lowering's own defect.
    /// The result of the method with the full name `name`, an instance's too.
    fn method_result(&self, name: &str, span: Span) -> Result<IrType, LowerError> {
        match instances::signature_of(name) {
            Some((_, ret)) => Ok(ret),
            None => self.sig_of(name, span),
        }
    }

    /// The types of its parameters, `self` first.
    fn method_types(&self, name: &str) -> Vec<IrType> {
        match instances::signature_of(name) {
            Some((params, _)) => params,
            None => self.fn_param_types.get(name).cloned().unwrap_or_default(),
        }
    }

    fn sig_of(&self, name: &str, span: crate::parser::lexer::Span) -> Result<IrType, LowerError> {
        self.fn_sigs
            .get(name)
            .cloned()
            .or_else(|| self.mono_sigs.borrow().get(name).cloned())
            .ok_or_else(|| {
                LowerError::rich(
                    "E0900",
                    crate::diagnostics::Diagnostic::error(format!(
                        "internal compiler error: no signature registered for `{name}`"
                    ))
                    .with_code("E0900")
                    .with_primary_span(span.start.0, span.end.0, None),
                )
            })
    }

    /// What the checker solved of the type of the expression at `span`
    /// (see `typeck::Hint`), this instance's type parameters substituted: a
    /// generic body is checked once, with its parameters open.
    fn typeck_hint(&self, span: crate::parser::lexer::Span) -> Option<typeck::Hint> {
        // THIR owns the type-flow stage now. For a span THIR saw, its hint is
        // authoritative: `None` means the checker left the expression open,
        // not that lowering should ask the HIR again. Only lowering-
        // synthesized spans THIR never saw use the HIR fallback.
        let hint = if crate::thir::is_source_span(span) {
            crate::thir::hint(span)
        } else {
            typeck::hint(span)
        };
        hint.map(|h| h.instantiate(&self.type_param_subs))
    }

    /// The checker's whole type for the expression at `span`, when it knows
    /// every part of it.
    fn typeck_type(&self, span: crate::parser::lexer::Span) -> Option<IrType> {
        self.typeck_hint(span).and_then(|h| h.known())
    }

    /// `lhs op rhs` for a compound assignment (`x op= v`) on a value of type
    /// `ty`: string `+=` concatenates, as `+` does.
    fn compound(&mut self, op: BinOp, lhs: ValueId, ty: &IrType, rhs: ValueId) -> ValueId {
        let result = self.builder.fresh_value();
        if *ty == IrType::Str && op == BinOp::Add {
            self.builder
                .push_instr(IrInstr::StrConcat { result, lhs, rhs }, Some(IrType::Str));
        } else {
            self.builder.push_instr(
                IrInstr::BinOp {
                    result,
                    op,
                    lhs,
                    rhs,
                    ty: ty.clone(),
                },
                Some(ty.clone()),
            );
        }
        result
    }

    /// Lowers short-circuit `&&` / `||` to SSA control flow.
    ///
    /// `a && b`:
    ///   eval a → cond
    ///   CondBr cond → rhs_bb, merge_bb(false)
    ///   rhs_bb: eval b → rhs_val, Br merge_bb(rhs_val)
    ///   merge_bb(result: bool): …
    ///
    /// `a || b`:
    ///   eval a → cond
    ///   CondBr cond → merge_bb(true), rhs_bb
    ///   rhs_bb: eval b → rhs_val, Br merge_bb(rhs_val)
    ///   merge_bb(result: bool): …
    fn lower_short_circuit(
        &mut self,
        op: AstBinOp,
        lhs: &AstExpr,
        rhs: &AstExpr,
        _span: Span,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (lhs, _) = self.lower_expr(lhs)?;
        self.lower_lazy_bool(lhs, matches!(op, AstBinOp::Or), Code::Ast(rhs), rhs.span())
    }

    fn lower_block(&mut self, block: &AstBlock) -> Result<Option<(ValueId, IrType)>, LowerError> {
        self.lower_block_with_keep_ref(block, false)
    }

    /// Lower a source-level `{ ... }` expression, bracketing it with a real
    /// structured scope. The markers survive every pass and are observed by
    /// the interpreter; this is what makes a block a genuine IR construct
    /// instead of a purely syntactic grouping.
    fn lower_scoped_block_expr(
        &mut self,
        block: &AstBlock,
        keep_ref: bool,
    ) -> Result<Option<(ValueId, IrType)>, LowerError> {
        // Compiler-synthesized blocks (scope_id == 0) carry no source scope.
        let tracked = block.scope_id != 0 && !self.builder.is_current_block_terminated();
        let scope = tracked.then(|| self.builder.alloc_drop_scope(None));
        if let Some(scope) = scope {
            self.builder.push_instr(IrInstr::EnterBlock { scope }, None);
            self.enter_drop_scope();
        }
        let result = self.lower_block_with_keep_ref(block, keep_ref);
        if let Some(scope) = scope {
            // A `break` / `return` / `continue` inside the block may have
            // terminated the current block; no instruction may follow a
            // terminator. Outer ExitBlock markers unwind such scopes.
            if !self.builder.is_current_block_terminated() {
                let keep_val = result
                    .as_ref()
                    .ok()
                    .and_then(|opt| opt.as_ref().map(|(v, _)| *v));
                self.exit_drop_scope_with_drops(keep_val.as_slice())?;
                self.builder.push_instr(IrInstr::ExitBlock { scope }, None);
            } else {
                self.exit_drop_scope();
            }
        }
        result
    }

    fn lower_block_with_keep_ref(
        &mut self,
        block: &AstBlock,
        keep_ref: bool,
    ) -> Result<Option<(ValueId, IrType)>, LowerError> {
        if block.stmts.is_empty() && block.tail.is_none() {
            // Its statements and value are found in THIR.
            let marker = synth_marker_at(block.span);
            let tb = match marker {
                Some(SynthMarker::Block(tb)) => Some(tb),
                Some(SynthMarker::Expr(_) | SynthMarker::Default(_)) => None,
                None => crate::thir::block_at(block.span),
            };
            if let Some(tb) = tb {
                if tb.tail.is_some() {
                    return Ok(Some(self.lower_thir_block_with_keep_ref(&tb, keep_ref)?));
                }
                self.lower_thir_block(&tb)?;
                return Ok(None);
            }
        }
        let wanted = self.take_wanted();
        self.lower_block_stmts(block)?;
        if let Some(tail) = &block.tail {
            self.builder.set_line_span(tail.span().start.0);
            if self.builder.is_current_block_terminated() {
                // Block was terminated early (e.g. break in body) — skip tail.
                Ok(None)
            } else {
                self.wanting(wanted.as_ref(), |this| {
                    if keep_ref {
                        this.lower_expr_keep_ref(tail)
                    } else {
                        this.lower_expr(tail)
                    }
                })
                .map(Some)
            }
        } else {
            Ok(None)
        }
    }

    /// Lowers just the statements of a block (no tail expression).
    fn lower_block_stmts(&mut self, block: &AstBlock) -> Result<(), LowerError> {
        if block.stmts.is_empty() && block.tail.is_none() {
            // Synthetic marker (see lower_expr): statements live in THIR.
            if let Some(SynthMarker::Block(tb)) = synth_marker_at(block.span) {
                self.lower_thir_block(&tb)?;
                return Ok(());
            }
            if let Some(tb) = crate::thir::block_at(block.span) {
                self.lower_thir_block(&tb)?;
                return Ok(());
            }
        }
        for (stmt, lent) in block.stmts.iter().zip(Stmts::of_ast(block).lends()) {
            if self.builder.is_current_block_terminated() {
                break;
            }
            self.lending(lent, |this| this.lower_stmt(stmt))?;
        }
        Ok(())
    }

    /// The name of program state variable `name`, as the builtins' operand.
    fn state_name(&mut self, name: &str) -> ValueId {
        let operand = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::ConstStr {
                result: operand,
                value: name.to_owned(),
            },
            Some(IrType::Str),
        );
        operand
    }

    /// Read program state variable `name`.
    fn state_get(&mut self, name: &str, ty: IrType) -> (ValueId, IrType) {
        let operand = self.state_name(name);
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BuiltinCall {
                result,
                name: "state_get".to_owned(),
                args: vec![operand],
                result_ty: ty.clone(),
            },
            Some(ty.clone()),
        );
        (result, ty)
    }

    /// Write program state variable `name`.
    fn state_set(&mut self, name: &str, value: ValueId) {
        let operand = self.state_name(name);
        let i64_ty = IrType::Scalar(DType::I64);
        let result = self.builder.fresh_value();
        self.builder.push_instr(
            IrInstr::BuiltinCall {
                result,
                name: "state_set".to_owned(),
                args: vec![operand, value],
                result_ty: i64_ty.clone(),
            },
            Some(i64_ty),
        );
    }

    fn lower_stmt(&mut self, stmt: &AstStmt) -> Result<(), LowerError> {
        let writeback_mark = self.ast_ref_writebacks.len();
        let pin_mark = self.pinned_indices.len();
        let lowered = self.lower_stmt_inner(stmt);
        self.unpin_indices(pin_mark);
        // A `&mut` of a field or element lent to no call (`val r = &mut
        // h.n`) would change only its copy (#193).
        if self.ast_ref_writebacks.len() > writeback_mark {
            let place = &self.ast_ref_writebacks[writeback_mark].3;
            let (span, whole) = (place.span(), matches!(place, AstExpr::Ident(_)));
            self.ast_ref_writebacks.truncate(writeback_mark);
            lowered?;
            return Err(Self::unlent_part_ref(span, whole));
        }
        lowered
    }

    fn lower_stmt_inner(&mut self, stmt: &AstStmt) -> Result<(), LowerError> {
        // Record source position for the debugger span table.
        let span_byte = match stmt {
            AstStmt::Let { span, .. } => Some(span.start.0),
            AstStmt::Expr(expr) => Some(expr.span().start.0),
            AstStmt::While { span, .. } => Some(span.start.0),
            AstStmt::Loop { span, .. } => Some(span.start.0),
            AstStmt::Break { span, .. } => Some(span.start.0),
            AstStmt::Continue { span, .. } => Some(span.start.0),
            AstStmt::ForRange { span, .. } => Some(span.start.0),
            AstStmt::Assign { span, .. } => Some(span.start.0),
            AstStmt::LetTuple { span, .. } => Some(span.start.0),
            AstStmt::Return { span, .. } => Some(span.start.0),
            AstStmt::Spawn { span, .. } => Some(span.start.0),
            AstStmt::ParFor { span, .. } => Some(span.start.0),
            AstStmt::ForEach { span, .. } => Some(span.start.0),
            AstStmt::MaskStmt { span, .. } => Some(span.start.0),
            AstStmt::HandleStmt { span, .. } => Some(span.start.0),
            AstStmt::Defer { span, .. } => Some(span.start.0),
            AstStmt::Select { span, .. } => Some(span.start.0),
            AstStmt::Yield { span, .. } => Some(span.start.0),
        };
        if let Some(byte) = span_byte {
            self.builder.set_span_byte(byte);
        }
        match stmt {
            AstStmt::Let {
                name,
                ty: ann_ty,
                init,
                ..
            } => {
                let resolved_ann = ann_ty.as_ref().map(|t| self.resolve_ty(t)).transpose()?;
                let keep_ref = resolved_ann
                    .as_ref()
                    .is_none_or(|t| matches!(t, IrType::MutRef(_)));
                let (mut val, mut ty) = self.wanting(resolved_ann.as_ref(), |this| {
                    if keep_ref {
                        this.lower_expr_keep_ref(init)
                    } else {
                        this.lower_expr(init)
                    }
                })?;

                // Cohersion: if the binding is annotated `dyn Trait` and the
                // initializer has a concrete struct type, materialize a
                // trait-object fat pointer via MakeTraitObject.
                if let Some(ref ann) = resolved_ann {
                    let (nv, nt) = self.coerce_to_trait_object(
                        val,
                        ty.clone(),
                        ann,
                        ann_ty.as_ref().expect("resolved_ann").span(),
                    )?;
                    val = nv;
                    ty = nt;
                    let written = ann_ty.as_ref().map(|t| t.span());
                    flows::check_bound(&ty, ann, init.span(), written)?;
                }

                // The annotation completes what the initialiser leaves open:
                let is_ref_binding = matches!(&**init, crate::parser::ast::AstExpr::Ref { .. })
                    || ann_ty
                        .as_ref()
                        .is_some_and(|t| is_shared_ref_ast_ty(t) || is_mut_ref_ast_ty(t));
                let is_shared_borrow_let =
                    matches!(&**init, crate::parser::ast::AstExpr::Ref { .. })
                        || ann_ty.as_ref().is_some_and(is_shared_ref_ast_ty);

                if !is_ref_binding {
                    let (moved, moved_ty) = self.consume_owned_ast(init, val, ty)?;
                    val = self.own_array(moved, &moved_ty, Self::ast_makes_array(init, &moved_ty));
                    ty = moved_ty;
                }

                if is_shared_borrow_let
                    && self.strict_ownership_active()
                    && !matches!(&**init, AstExpr::Ref { .. })
                {
                    let place = self
                        .resolve_ast_place_slot_only(init)
                        .map(|(slot, path, _)| (slot, path));
                    (val, ty) = self.emit_borrow_marker(val, ty, false, place, init.span());
                }

                if is_ref_binding {
                    self.hold_lent(val, &ty);
                }
                if !name.name.starts_with('_') {
                    self.builder.name_value(val, &name.name);
                }
                self.bind_scope_var(name.name.clone(), val, ty.clone());
                if name.name != "_" {
                    self.record_assign_place(&name.name, None, val, name.span);
                }
                if !is_ref_binding {
                    self.own_binding(&name.name, val, &ty);
                }
                if is_shared_borrow_let {
                    self.record_shared_binding(&name.name, val);
                }
                Ok(())
            }
            AstStmt::LetTuple {
                names, init, span, ..
            } => {
                // THIR desugared this statement into a temporary plus one
                // component per bound name. Use that shape. A missing entry is
                // an internal error, not a reason to re-derive the statement
                // from the AST: the AST walk is no longer authoritative here.
                let info = crate::thir::let_tuple(*span).ok_or_else(|| {
                    crate::thir::incomplete(vec![format!(
                        "lowering needs THIR for the tuple destructuring at byte {}",
                        span.start.0
                    )])
                })?;
                if info.components.len() != names.len() {
                    return Err(crate::thir::incomplete(vec![format!(
                        "tuple destructuring at byte {} has {} THIR component(s) for {} name(s)",
                        span.start.0,
                        info.components.len(),
                        names.len()
                    )]));
                }
                let (tuple_val, tuple_ty) = self.lower_expr(init)?;
                let (tuple_val, tuple_ty) = self.consume_owned_ast(init, tuple_val, tuple_ty)?;
                let elem_types = match &tuple_ty {
                    IrType::Tuple(elems) => elems.clone(),
                    IrType::Struct { fields, .. } => {
                        // Struct destructuring by position: (a, b) = struct_val
                        if names.len() != fields.len() {
                            return Err(LowerError::rich(
                                "E0125",
                                crate::diagnostics::Diagnostic::error(format!(
                                    "the record has {} fields but {} names are bound",
                                    fields.len(),
                                    names.len()
                                ))
                                .with_primary_span(
                                    span.start.0,
                                    span.end.0,
                                    None,
                                ),
                            ));
                        }
                        for (i, name) in names.iter().enumerate() {
                            // THIR's layout index, when it still names the
                            // same field. Open/generic bases fall back to the
                            // position lowering's type proves.
                            let field_index = match info.components.get(i) {
                                Some(c)
                                    if c.kind == crate::thir::ThirDestructureKind::Field
                                        && c.index < fields.len()
                                        && c.field
                                            .as_deref()
                                            .map(|f| f == fields[c.index].0.as_str())
                                            .unwrap_or(true) =>
                                {
                                    c.index
                                }
                                _ => i,
                            };
                            let elem_ty = fields[field_index].1.clone();
                            let result = self.builder.fresh_value();
                            self.builder.push_instr(
                                IrInstr::GetField {
                                    result,
                                    base: tuple_val,
                                    field_index,
                                    result_ty: elem_ty.clone(),
                                },
                                Some(elem_ty.clone()),
                            );
                            self.bind_scope_var(name.name.clone(), result, elem_ty.clone());
                            self.own_binding(&name.name, result, &elem_ty);
                        }
                        return Ok(());
                    }
                    _ => {
                        return Err(LowerError::rich(
                            "E0124",
                            crate::diagnostics::Diagnostic::error(format!(
                                "destructuring needs a tuple, but this is `{}`",
                                hints::type_name(&tuple_ty)
                            ))
                            .with_primary_span(
                                span.start.0,
                                span.end.0,
                                None,
                            ),
                        ));
                    }
                };
                if names.len() != elem_types.len() {
                    return Err(LowerError::rich(
                        "E0125",
                        crate::diagnostics::Diagnostic::error(format!(
                            "the tuple has {} elements but {} names are bound",
                            elem_types.len(),
                            names.len()
                        ))
                        .with_primary_span(span.start.0, span.end.0, None),
                    ));
                }
                for (i, name) in names.iter().enumerate() {
                    // A known tuple carries its element index in THIR. An
                    // open destructuring keeps the source position.
                    let index = match info.components.get(i) {
                        Some(c)
                            if c.kind == crate::thir::ThirDestructureKind::Tuple
                                && c.index < elem_types.len() =>
                        {
                            c.index
                        }
                        _ => i,
                    };
                    let elem_ty = elem_types[index].clone();
                    let result = self.builder.fresh_value();
                    self.builder.push_instr(
                        IrInstr::GetElement {
                            result,
                            base: tuple_val,
                            index,
                            result_ty: elem_ty.clone(),
                        },
                        Some(elem_ty.clone()),
                    );
                    self.bind_scope_var(name.name.clone(), result, elem_ty.clone());
                    self.own_binding(&name.name, result, &elem_ty);
                }
                Ok(())
            }
            AstStmt::Expr(expr) => self.lower_discarded(Code::Ast(expr)),
            AstStmt::While {
                cond, body, label, ..
            } => self.lower_while(Code::Ast(cond), Code::AstBlock(body), label),
            AstStmt::ForRange {
                var,
                start,
                end,
                body,
                inclusive,
                step,
                label,
                span,
            } => self.lower_for_range(
                &var.name,
                Code::Ast(start),
                Code::Ast(end),
                Code::AstBlock(body),
                *inclusive,
                step.as_deref().map(Code::Ast),
                label,
                *span,
            ),
            AstStmt::Loop { body, label, .. } => self.lower_loop(Code::AstBlock(body), label),
            AstStmt::Break { label, span, .. } => self.lower_break(label, *span),
            AstStmt::Continue { label, span, .. } => self.lower_continue(label, *span),
            AstStmt::Assign {
                target,
                op,
                value,
                span,
            } => {
                match target.as_ref() {
                    // Assignment to program state (unless a local shadows it).
                    AstExpr::Ident(ident)
                        if !self.scope.contains_key(&ident.name)
                            && self.module.state_slot(&ident.name).is_some() =>
                    {
                        let state_ty = self
                            .module
                            .state_slot(&ident.name)
                            .map(|(_, ty)| ty.clone())
                            .expect("checked by the guard");
                        let (value_val, value_ty) = if let Some(bin_op) = op {
                            let (current, _) = self.state_get(&ident.name, state_ty.clone());
                            let (rhs_val, _) = self.lower_expr(value)?;
                            (self.compound(*bin_op, current, &state_ty, rhs_val), state_ty.clone())
                        } else {
                            self.lower_assigned(value, Some(&state_ty))?
                        };
                        if !assignable(&value_ty, &state_ty) {
                            return Err(LowerError::TypeMismatch {
                                expected: format!("{state_ty} (the type of program state '{}')", ident.name),
                                found: hints::type_name(&value_ty),
                                span: *span,
                            });
                        }
                        self.state_set(&ident.name, value_val);
                        Ok(())
                    }
                    // Plain identifier assignment: rebind the name in scope (SSA-style),
                    // or store through the mutable cell when the variable is `&mut`-borrowed.
                    AstExpr::Ident(ident) => {
                        let resolved = self.resolve_unqualified_name(&ident.name);
                        if let Some((cell, elem_ty)) = self.cell_vars.get(&resolved).cloned() {
                            let new_val = if let Some(bin_op) = op {
                                let (lhs_val, lhs_ty) = self
                                    .load_scope_var(&resolved)
                                    .expect("checked in cell_vars");
                                let (rhs_val, _) = self.lower_expr(value)?;
                                self.compound(*bin_op, lhs_val, &lhs_ty, rhs_val)
                            } else {
                                let (val, val_ty) = self.lower_assigned(value, Some(&elem_ty))?;
                                if !assignable(&val_ty, &elem_ty) {
                                    return Err(LowerError::TypeMismatch {
                                        expected: hints::type_name(&elem_ty),
                                        found: hints::type_name(&val_ty),
                                        span: *span,
                                    });
                                }
                                val
                            };
                            self.builder.name_value(new_val, &ident.name);
                            self.record_assign_place(&ident.name, None, new_val, *span);
                            self.builder.push_instr(
                                IrInstr::CellStore {
                                    cell,
                                    value: new_val,
                                },
                                None,
                            );
                            return Ok(());
                        }
                        let new_val = if let Some(bin_op) = op {
                            let (lhs_val, lhs_ty) = self
                                .scope
                                .get(&ident.name)
                                .cloned()
                                .or_else(|| self.scope.get(&resolved).cloned())
                                .ok_or_else(|| {
                                    LowerError::rich(
                                        "E0100",
                                        crate::diagnostics::Diagnostic::error(format!(
                                            "cannot find `{}` in this scope",
                                            ident.name
                                        ))
                                        .with_primary_span(span.start.0, span.end.0, None),
                                    )
                                })?;
                            let (rhs_val, _) = self.lower_expr(value)?;
                            (self.compound(*bin_op, lhs_val, &lhs_ty, rhs_val), lhs_ty)
                        } else {
                            let expected_ty = self
                                .scope
                                .get(&ident.name)
                                .or_else(|| self.scope.get(&resolved))
                                .map(|(_, ty)| ty.clone());
                            let new_val = self.lower_assigned(value, expected_ty.as_ref())?;
                            if let Some(want) = &expected_ty {
                                flows::check_bound(&new_val.1, want, value.span(), None)?;
                            }
                            new_val
                        };
                        self.drop_before_reassign(&ident.name, new_val.0);
                        self.mark_owned(new_val.0, &new_val.1);
                        self.builder.name_value(new_val.0, &ident.name);
                        self.record_assign_place(&ident.name, None, new_val.0, *span);
                        self.scope.insert(ident.name.clone(), (new_val.0, new_val.1));
                        Ok(())
                    }
                    AstExpr::Deref { expr: ptr_expr, .. } => {
                        self.lower_deref_assign(ptr_expr, *op, value, *span)
                    }
                    // Array element store: `arr[i] = value`  or  tensor store
                    AstExpr::Index {
                        base,
                        indices,
                        span,
                    } => {
                        // `a[i][j] = v`: `a[i]` is read once, with its parent and
                        // index kept for the write-back below (#170).
                        let (base_val, base_ty, chain) = self.lower_element_place(base)?;
                        // Arrays, slices and lists (in place), or a tensor.
                        let (single, elem_ty) = match &base_ty {
                            IrType::Array { elem, .. } | IrType::Slice { elem, .. } | IrType::List(elem) => (true, (**elem).clone()),
                            IrType::Tensor { dtype, .. } => (false, IrType::Scalar(*dtype)),
                            other => return Err(not_indexable(other, *span)),
                        };
                        if single && indices.len() != 1 {
                            return Err(LowerError::rich("E0125", crate::diagnostics::Diagnostic::error(format!("`{}` takes exactly 1 index", hints::type_name(&base_ty))).with_primary_span(span.start.0, span.end.0, None)));
                        }
                        let mut idx_vals = Vec::new();
                        for idx in indices {
                            let (iv, _) = self.lower_expr(idx)?;
                            idx_vals.push(iv);
                        }
                        let (mut value_val, _) = match op {
                            Some(_) => self.lower_expr(value)?,
                            None => self.lower_assigned(value, Some(&elem_ty))?,
                        };
                        // `x[i] op= v`: the element now, combined with `v`.
                        if let Some(bin_op) = op {
                            let current = self.builder.fresh_value();
                            let load = match &base_ty {
                                IrType::Array { .. } | IrType::Slice { .. } => IrInstr::ArrayLoad { result: current, array: base_val, index: idx_vals[0], elem_ty: elem_ty.clone() },
                                IrType::List(_) => IrInstr::ListGet { result: current, list: base_val, index: idx_vals[0], elem_ty: elem_ty.clone() },
                                _ => IrInstr::Load { result: current, tensor: base_val, indices: idx_vals.clone(), result_ty: elem_ty.clone() },
                            };
                            self.builder.push_instr(load, Some(elem_ty.clone()));
                            value_val = self.compound(*bin_op, current, &elem_ty, value_val);
                        }
                        let store = match &base_ty {
                            IrType::Array { .. } | IrType::Slice { .. } => IrInstr::ArrayStore { array: base_val, index: idx_vals[0], value: value_val },
                            IrType::List(_) => IrInstr::ListSet { list: base_val, index: idx_vals[0], value: value_val },
                            _ => IrInstr::Store { tensor: base_val, indices: idx_vals, value: value_val },
                        };
                        self.builder.push_instr(store, None);
                        if matches!(base_ty, IrType::Array { .. }) {
                            self.write_back_element(base, base_val, chain, *span)?;
                        }
                        Ok(())
                    }
                    AstExpr::FieldAccess { .. } | AstExpr::TupleIndex { .. } => {
                        let target = self.pin_indices_ast(target)?;
                        let value_val = self.lower_assign_rhs(*op, &target, value)?;
                        match &target {
                            AstExpr::FieldAccess { base, field, span } => {
                                self.lower_field_assignment(base, field, value_val, *span)
                            }
                            AstExpr::TupleIndex { base, index, span } => {
                                self.lower_tuple_assignment(base, *index, value_val, *span)
                            }
                            _ => unreachable!("pinning keeps the shape"),
                        }
                    }
                    _ => Err(LowerError::rich("E0128", crate::diagnostics::Diagnostic::error("cannot assign to this: the left of `=` must be a variable, an index, a field or a tuple element".to_string()).with_primary_span(span.start.0, span.end.0, None))),
                }
            }
            AstStmt::Return { value, span, .. } => {
                let ret_values = if let Some(expr) = value {
                    let expected_ret = self.current_return_ty.clone();
                    let (val, ty) = self.lower_expr_for_expected_ty(expr, expected_ret.as_ref())?;
                    let (val, ty) = self.consume_owned_ast(expr, val, ty)?;
                    // If the function returns `dyn Trait` and we're returning a
                    // concrete struct, coerce it via MakeTraitObject.
                    let (val, _ty) = if let Some(expected) = self.current_return_ty.clone() {
                        self.coerce_to_trait_object(val, ty, &expected, *span)?
                    } else {
                        (val, ty)
                    };
                    vec![val]
                } else {
                    vec![]
                };
                self.leave_function(&ret_values)?;
                self.builder
                    .push_instr(IrInstr::Return { values: ret_values }, None);
                Ok(())
            }

            AstStmt::Spawn { body, span, group } => {
                // Lambda-lift the spawn body into a function __spawn_N().
                let counter = self.lambda_counter.get();
                self.lambda_counter.set(counter + 1);
                let fn_name = format!("__spawn_{}", counter);
                note_lambda_owner(&fn_name, self.builder.func_name());

                // Seed the lifted scope with all visible bindings, then remove
                // unused parameters after lowering. Inspecting IR operands also
                // handles indexed/named arguments, shadowing, and nested tasks
                // without a second, potentially incomplete AST name walker.
                let mut capture_names: Vec<String> = self.scope.keys().cloned().collect();
                capture_names.sort();
                let mut captures: Vec<(String, ValueId, IrType)> = Vec::new();
                let mut capture_scope_ids: Vec<(ValueId, ValueId)> = Vec::new();
                for name in &capture_names {
                    let Some(orig_vid) = self.scope.get(name).map(|(v, _)| *v) else {
                        continue;
                    };
                    if let Some((loaded_vid, ty)) = self.load_scope_var(name) {
                        captures.push((name.clone(), loaded_vid, ty));
                        capture_scope_ids.push((orig_vid, loaded_vid));
                    }
                }

                let lifted_params: Vec<crate::ir::function::Param> = captures
                    .iter()
                    .map(|(name, _, ty)| crate::ir::function::Param {
                        name: name.clone(),
                        ty: ty.clone(),
                    })
                    .collect();

                // Build the lifted function with a synthetic AstBlock.
                let ast_block = AstBlock {
                    scope_id: 0,
                    stmts: body.clone(),
                    tail: None,
                    span: *span,
                };
                let temp_builder = IrFunctionBuilder::new(
                    &fn_name,
                    lifted_params.clone(),
                    IrType::Scalar(DType::I64),
                );
                let mut spawn_lowerer =
                    self.new_sub_lowerer(temp_builder, Code::AstBlock(&ast_block));
                let entry = spawn_lowerer.builder.create_block(Some("entry"));
                spawn_lowerer.builder.set_current_block(entry);
                // Track outer_val → inner_val mapping to propagate chan_elem_types back.
                let mut capture_val_map: Vec<(ValueId, ValueId)> = Vec::new();
                for ((name, outer_val, ty), (orig_vid, _)) in
                    captures.iter().zip(capture_scope_ids.iter())
                {
                    let inner_val =
                        spawn_lowerer
                            .builder
                            .add_block_param(entry, Some(name), ty.clone());
                    spawn_lowerer.bind_copy(name, inner_val, ty.clone());
                    capture_val_map.push((*orig_vid, inner_val));
                    if *outer_val != *orig_vid {
                        capture_val_map.push((*outer_val, inner_val));
                    }
                }
                // Pre-populate spawn_lowerer's chan_elem_types from parent (inner val → elem ty).
                for (outer_val, inner_val) in &capture_val_map {
                    if let Some(elem_ty) = self.chan_elem_types.get(outer_val) {
                        spawn_lowerer
                            .chan_elem_types
                            .insert(*inner_val, elem_ty.clone());
                    }
                }
                spawn_lowerer.lower_block(&ast_block)?;
                // Propagate any new chan_elem_types discovered in spawn back to parent.
                for (outer_val, inner_val) in &capture_val_map {
                    if let Some(elem_ty) = spawn_lowerer.chan_elem_types.get(inner_val) {
                        self.chan_elem_types
                            .entry(*outer_val)
                            .or_insert_with(|| elem_ty.clone());
                    }
                }
                // Emit a return of 0 if not already terminated.
                let dummy_ret = spawn_lowerer.builder.fresh_value();
                spawn_lowerer.builder.push_instr(
                    IrInstr::ConstInt {
                        result: dummy_ret,
                        value: 0,
                        ty: IrType::Scalar(DType::I64),
                    },
                    Some(IrType::Scalar(DType::I64)),
                );
                spawn_lowerer.builder.push_instr(
                    IrInstr::Return {
                        values: vec![dummy_ret],
                    },
                    None,
                );
                spawn_lowerer.builder.seal_unterminated_blocks();
                let mut ir_func = spawn_lowerer.builder.build();
                Self::prepare_worker_captures(&mut ir_func, &mut captures, 0, *span)?;
                self.lifted_fns.borrow_mut().push(ir_func);

                let capture_vals = self.spawn_arguments(captures, *span)?;
                if let Some(group_expr) = group {
                    let (group_val, _) = self.lower_expr(group_expr)?;
                    self.builder.push_instr(
                        IrInstr::TaskGroupSpawn {
                            group: group_val,
                            body_fn: fn_name,
                            args: capture_vals,
                        },
                        None,
                    );
                } else {
                    self.builder.push_instr(
                        IrInstr::Spawn {
                            body_fn: fn_name,
                            args: capture_vals,
                        },
                        None,
                    );
                }
                let _ = span;
                Ok(())
            }

            AstStmt::ForEach {
                var,
                iter,
                body,
                span,
                label,
            } => self.lower_foreach(
                &var.name,
                Code::Ast(iter),
                Code::AstBlock(body),
                label,
                *span,
            ),

            AstStmt::ParFor {
                var,
                start,
                end,
                body,
                inclusive,
                span,
                ..
            } => {
                // Lambda-lift body into __par_body_N(var: i64, captures...) { body }.
                let counter = self.lambda_counter.get();
                self.lambda_counter.set(counter + 1);
                let fn_name = format!("__par_body_{}", counter);
                note_lambda_owner(&fn_name, self.builder.func_name());

                // Collect outer-scope captures (all in-scope variables except
                // the loop var), sorted by name so the generated
                // `__par_body_N` signature does not depend on `HashMap`
                // iteration order. See the note in `lower_lambda`.
                let mut capture_names: Vec<String> = self
                    .scope
                    .keys()
                    .filter(|name| *name != &var.name)
                    .cloned()
                    .collect();
                capture_names.sort();
                let mut captures: Vec<(String, ValueId, IrType)> = Vec::new();
                for name in &capture_names {
                    if let Some((vid, ty)) = self.load_scope_var(name) {
                        captures.push((name.clone(), vid, ty));
                    }
                }
                // Reject mutation of a captured collection from the loop body.
                //
                // `par for` runs its body on several OS threads. A captured
                // `list` or `map` mutated from inside is a data race: the
                // runtime now locks the collection primitives, so it will not
                // corrupt memory, but the *result* is still order-dependent and
                // the program is not deterministic. Locking makes it survivable;
                // it does not make it correct.
                //
                // A language whose selling point is a statically verifiable
                // autonomy layer should not admit a race through the front door,
                // and the captures are already enumerated here, so the check
                // costs nothing.
                //
                // Limit, stated plainly: this catches a mutating builtin applied
                // directly to a captured name. Mutation reached through a
                // user-defined function is not detected — that needs
                // interprocedural analysis. False negatives, never false
                // positives.
                {
                    let captured_names: std::collections::HashSet<&str> =
                        captures.iter().map(|(n, _, _)| n.as_str()).collect();
                    let mut offender: Option<(String, String)> = None;
                    find_captured_mutation(body, &captured_names, &mut offender);
                    if let Some((coll, op)) = offender {
                        return Err(LowerError::Rejected {
                            detail: format!("`par for` body mutates the captured collection `{}` via `{}`.\nIterations run concurrently, so the result depends on thread scheduling.\nUse `atomic` for a shared counter, or build a per-iteration value and combine after the loop.", coll, op),
                            span: *span,
                        });
                    }
                }

                // Build params: loop var first, then captures.
                let mut params = vec![crate::ir::function::Param {
                    name: var.name.clone(),
                    ty: IrType::Scalar(DType::I64),
                }];
                for (name, _, ty) in &captures {
                    params.push(crate::ir::function::Param {
                        name: name.clone(),
                        ty: ty.clone(),
                    });
                }

                let temp_builder =
                    IrFunctionBuilder::new(&fn_name, params, IrType::Scalar(DType::I64));
                let mut body_lowerer = self.new_sub_lowerer(temp_builder, Code::AstBlock(body));
                let entry = body_lowerer.builder.create_block(Some("entry"));
                body_lowerer.builder.set_current_block(entry);
                // Add loop var as first block param.
                let var_val = body_lowerer.builder.add_block_param(
                    entry,
                    Some(&var.name),
                    IrType::Scalar(DType::I64),
                );
                body_lowerer.bind_copy(&var.name, var_val, IrType::Scalar(DType::I64));
                // Add capture params.
                for (name, _, ty) in &captures {
                    let inner_val =
                        body_lowerer
                            .builder
                            .add_block_param(entry, Some(name), ty.clone());
                    body_lowerer.bind_copy(name, inner_val, ty.clone());
                    if self.worker_needs_exclusive_owner(ty) {
                        body_lowerer.record_shared_binding(name, inner_val);
                    }
                }
                body_lowerer.lower_block(body)?;
                body_lowerer.end_worker_body()?;
                body_lowerer.builder.seal_unterminated_blocks();
                let mut ir_func = body_lowerer.builder.build();
                Self::prepare_worker_captures(&mut ir_func, &mut captures, 1, *span)?;
                self.lifted_fns.borrow_mut().push(ir_func);

                let (start_val, _) = self.lower_expr(start)?;
                let (end_val, _) = self.lower_expr(end)?;
                let var_id = self.builder.fresh_value();
                let capture_vals: Vec<ValueId> = captures.iter().map(|(_, v, _)| *v).collect();
                // The loop's own position, for an error in starting it (a GPU
                // launch): the statement's went to its first instruction.
                self.builder.set_span_byte(span.start.0);
                self.builder.push_instr(
                    IrInstr::ParFor {
                        var: var_id,
                        start: start_val,
                        end: end_val,
                        inclusive: *inclusive,
                        body_fn: fn_name,
                        args: capture_vals,
                    },
                    None,
                );
                Ok(())
            }
            AstStmt::MaskStmt { body, .. } => {
                self.in_scope(|_| None, |this| this.lower_block(body).map(|_| ()))
            }
            AstStmt::HandleStmt {
                expr,
                arms,
                return_ty,
                ..
            } => {
                let arms: Vec<_> = arms.iter().map(handlers::Arm::from).collect();
                self.lower_handle(Code::Ast(expr), &arms, return_ty)?;
                Ok(())
            }
            AstStmt::Defer { expr, .. } => {
                let hidden = self.hidden.len();
                self.drop_stack
                    .push(AtExit::DeferAst(expr.as_ref().clone(), hidden));
                Ok(())
            }
            AstStmt::Yield { expr, .. } => {
                self.lower_expr(expr)?;
                Ok(())
            }
            AstStmt::Select {
                arms,
                default,
                span,
            } => {
                let arms: Vec<control::SelectArm> = arms
                    .iter()
                    .map(|arm| control::SelectArm {
                        binding: &arm.binding,
                        channel: Code::Ast(&arm.channel),
                        body: Code::AstBlock(&arm.body),
                    })
                    .collect();
                self.lower_select(&arms, default.as_deref().map(Code::AstBlock), *span)
            }
        }
    }

    fn lower_assign_rhs(
        &mut self,
        op: Option<BinOp>,
        target: &AstExpr,
        value: &AstExpr,
    ) -> Result<ValueId, LowerError> {
        if let Some(bin_op) = op {
            let (lhs_val, lhs_ty) = self.lower_expr(target)?;
            let (rhs_val, _) = self.lower_expr(value)?;
            Ok(self.compound(bin_op, lhs_val, &lhs_ty, rhs_val))
        } else {
            let want = self.ast_place_type(target);
            Ok(self.lower_assigned(value, want.as_ref())?.0)
        }
    }

    /// AST counterpart of `lower_thir_assigned`.
    fn lower_assigned(
        &mut self,
        value: &AstExpr,
        want: Option<&IrType>,
    ) -> Result<(ValueId, IrType), LowerError> {
        let (val, ty) = self.lower_expr_for_expected_ty(value, want)?;
        let (val, ty) = self.consume_owned_ast(value, val, ty)?;
        let made = Self::ast_makes_array(value, &ty);
        Ok((self.own_array(val, &ty, made), ty))
    }

    /// AST counterpart of `thir_place_type`.
    fn ast_place_type(&self, expr: &AstExpr) -> Option<IrType> {
        match expr {
            AstExpr::Ident(ident) => self.variable_type(&ident.name),
            AstExpr::FieldAccess { base, field, .. } => {
                self.field_type(&self.ast_place_type(base)?, field)
            }
            AstExpr::TupleIndex { base, index, .. } => {
                let of = self.ast_place_type(base)?;
                self.payload_type(&of, *index)
                    .or_else(|| part_type(of, Some(*index)))
            }
            AstExpr::Index { base, .. } => part_type(self.ast_place_type(base)?, None),
            AstExpr::Deref { expr, .. } => self.ast_place_type(expr),
            _ => None,
        }
        .or_else(|| self.typeck_type(expr.span()))
    }

    /// The type of what the variable or program state `name` holds. For one
    /// that is a reference, of what it refers to.
    fn variable_type(&self, name: &str) -> Option<IrType> {
        let resolved = self.resolve_unqualified_name(name);
        let local = self
            .cell_vars
            .get(&resolved)
            .or_else(|| self.scope.get(name))
            .or_else(|| self.scope.get(&resolved))
            .map(|(_, ty)| ty);
        match local.or_else(|| self.module.state_slot(name).map(|(_, ty)| ty))? {
            IrType::MutRef(inner) => Some((**inner).clone()),
            ty => Some(ty.clone()),
        }
    }

    /// The type of the field `field` of a record of type `ty`.
    fn field_type(&self, ty: &IrType, field: &str) -> Option<IrType> {
        let IrType::Struct { name, fields } = ty else {
            return None;
        };
        let fields = if fields.is_empty() {
            &self.lookup_struct_def(name)?[..]
        } else {
            &fields[..]
        };
        let (_, ty) = fields.iter().find(|(name, _)| name == field)?;
        Some(ty.clone())
    }

    /// AST counterpart of `lower_thir_element_place` (#170).
    #[allow(clippy::type_complexity)]
    fn lower_element_place(
        &mut self,
        expr: &AstExpr,
    ) -> Result<(ValueId, IrType, Vec<(ValueId, IrType, ValueId)>), LowerError> {
        if let AstExpr::Index {
            base,
            indices,
            span,
        } = expr
        {
            if indices.len() == 1 {
                let (pv, pt, mut chain) = self.lower_element_place(base)?;
                let (iv, _) = self.lower_expr(&indices[0])?;
                let result = self.builder.fresh_value();
                let (load, elem_ty) = match &pt {
                    IrType::List(elem) => (
                        IrInstr::ListGet {
                            result,
                            list: pv,
                            index: iv,
                            elem_ty: (**elem).clone(),
                        },
                        (**elem).clone(),
                    ),
                    IrType::Array { elem, .. } | IrType::Slice { elem, .. } => (
                        IrInstr::ArrayLoad {
                            result,
                            array: pv,
                            index: iv,
                            elem_ty: (**elem).clone(),
                        },
                        (**elem).clone(),
                    ),
                    IrType::Tensor { dtype, .. } => {
                        chain.clear();
                        let et = IrType::Scalar(*dtype);
                        (
                            IrInstr::Load {
                                result,
                                tensor: pv,
                                indices: vec![iv],
                                result_ty: et.clone(),
                            },
                            et,
                        )
                    }
                    other => return Err(not_indexable(other, *span)),
                };
                self.builder.push_instr(load, Some(elem_ty.clone()));
                chain.push((pv, pt, iv));
                // An array of arrays is shared with the other copies of what
                // it was read from: change one of this place's own.
                let own = self.part_array(result, &elem_ty);
                return Ok((own, elem_ty, chain));
            }
        }
        let (v, t) = self.lower_expr(expr)?;
        // A variable's array is its own already.
        let part = matches!(
            expr,
            AstExpr::FieldAccess { .. } | AstExpr::TupleIndex { .. }
        );
        let v = if part { self.part_array(v, &t) } else { v };
        Ok((v, t, Vec::new()))
    }

    /// No binding or enclosing container can receive this array after the
    /// store. Only reject arrays with value semantics. A shared container
    /// returned by a call can still make a write visible to its owner.
    fn check_array_temporary(&self, value: ValueId, span: Span) -> Result<(), LowerError> {
        if self
            .builder
            .value_type(value)
            .is_some_and(|ty| self.is_value_array(ty))
        {
            return Err(LowerError::rich(
                "E0128",
                crate::diagnostics::Diagnostic::error("cannot assign to an element of a temporary array")
                    .with_primary_span(span.start.0, span.end.0, Some("this array is discarded after the assignment".into()))
                    .with_help("bind the array to a variable before changing it, or index the original container directly"),
            ));
        }
        Ok(())
    }

    /// AST counterpart of `write_back_thir_element` (#170).
    fn write_back_element(
        &mut self,
        place: &AstExpr,
        value: ValueId,
        chain: Vec<(ValueId, IrType, ValueId)>,
        span: Span,
    ) -> Result<(), LowerError> {
        let mut cur = value;
        for (pv, pt, iv) in chain.into_iter().rev() {
            let store = if matches!(pt, IrType::List(_)) {
                IrInstr::ListSet {
                    list: pv,
                    index: iv,
                    value: cur,
                }
            } else {
                IrInstr::ArrayStore {
                    array: pv,
                    index: iv,
                    value: cur,
                }
            };
            self.builder.push_instr(store, None);
            if !matches!(pt, IrType::Array { .. }) {
                return Ok(());
            }
            cur = pv;
        }
        let mut root = place;
        while let AstExpr::Index { base, indices, .. } = root {
            if indices.len() != 1 {
                break;
            }
            root = base;
        }
        match root {
            AstExpr::FieldAccess { base, field, .. } => {
                self.lower_field_assignment(base, field, cur, span)
            }
            AstExpr::TupleIndex { base, index, .. } => {
                self.lower_tuple_assignment(base, *index, cur, span)
            }
            AstExpr::Ident(id) => {
                self.store_array_root(&id.name, cur);
                Ok(())
            }
            AstExpr::Deref { expr, .. } => {
                if let (cell, IrType::MutRef(_)) = self.lower_expr_keep_ref(expr)? {
                    self.builder
                        .push_instr(IrInstr::CellStore { cell, value: cur }, None);
                }
                Ok(())
            }
            _ => self.check_array_temporary(cur, root.span()),
        }
    }

    fn lower_field_assignment(
        &mut self,
        base: &AstExpr,
        field: &str,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let place = self.resolve_ast_place_slot_only(base);
        let part = match &place {
            Some((_, _, IrType::Struct { fields, .. })) => {
                fields.iter().position(|(n, _)| n == field)
            }
            _ => None,
        };
        let root = Self::ast_place_root_name(base).map(str::to_owned);
        let began = part.is_some_and(|i| self.begin_part_write(root.as_deref(), place, i, span));
        let done = self.lower_field_assignment_inner(base, field, value_val, span);
        if began {
            self.part_write_recorded = false;
        }
        done
    }

    fn lower_field_assignment_inner(
        &mut self,
        base: &AstExpr,
        field: &str,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        // A local record is read field by field below, not as a whole.
        let (base_val, base_ty, local_place) = match self.load_ast_field_assign_base(base) {
            Some(found) => {
                let (v, t, place) = found?;
                (v, t, Some(place))
            }
            None => {
                let (v, t) = self.lower_expr(base)?;
                (v, t, None)
            }
        };
        let struct_fields = match &base_ty {
            IrType::Struct { fields, .. } => fields.clone(),
            _ => {
                return Err(LowerError::rich(
                    "E0124",
                    crate::diagnostics::Diagnostic::error(format!(
                        "cannot assign a field of `{}`: only records have fields",
                        hints::type_name(&base_ty)
                    ))
                    .with_primary_span((span).start.0, (span).end.0, None),
                ));
            }
        };
        let field_index = struct_fields
            .iter()
            .position(|(n, _)| n == field)
            .ok_or_else(|| {
                LowerError::rich(
                    "E0113",
                    crate::diagnostics::Diagnostic::error(format!(
                        "this record has no field `{}`",
                        field
                    ))
                    .with_primary_span((span).start.0, (span).end.0, None),
                )
            })?;

        // `b.items = [4, 5]` for a `list<i64>` field (#168).
        let value_val = match self.builder.value_type(value_val).cloned() {
            Some(vty @ IrType::Array { .. }) => {
                let want = struct_fields[field_index].1.clone();
                self.coerce_to_elem(Some(&want), value_val, vty, span)?.0
            }
            _ => value_val,
        };
        if let Some(place) = &local_place {
            let kept: Vec<usize> = (0..struct_fields.len())
                .filter(|&i| i != field_index)
                .collect();
            self.record_read_fields(place, &kept, base.span());
        }
        let (result, result_ty) = self.rebuild_with(base_val, base_ty, field_index, value_val);
        self.store_aggregate_to_base(
            base,
            field_index,
            result,
            result_ty,
            span,
            "cannot assign to this field: it must belong to a variable",
        )
    }

    /// `base` built again with `value` as its part `index`: what `base.f = v`
    /// and `base.0 = v` store. The other parts move over as they are.
    pub(super) fn rebuild_with(
        &mut self,
        base: ValueId,
        ty: IrType,
        index: usize,
        value: ValueId,
    ) -> (ValueId, IrType) {
        let parts: Vec<IrType> = match &ty {
            IrType::Struct { fields, .. } => fields.iter().map(|(_, t)| t.clone()).collect(),
            IrType::Tuple(elems) => elems.clone(),
            other => unreachable!("`{other}` has no parts to assign"),
        };
        let is_tuple = matches!(ty, IrType::Tuple(_));
        let mut built = Vec::with_capacity(parts.len());
        for (i, part_ty) in parts.into_iter().enumerate() {
            if i == index {
                built.push(value);
                continue;
            }
            let result = self.builder.fresh_value();
            let result_ty = part_ty.clone();
            let read = if is_tuple {
                IrInstr::GetElement {
                    result,
                    base,
                    index: i,
                    result_ty,
                }
            } else {
                IrInstr::GetField {
                    result,
                    base,
                    field_index: i,
                    result_ty,
                }
            };
            self.builder.push_instr(read, Some(part_ty));
            built.push(result);
        }
        let result = self.builder.fresh_value();
        let make = if is_tuple {
            IrInstr::MakeTuple {
                result,
                elements: built,
                result_ty: ty.clone(),
            }
        } else {
            IrInstr::MakeStruct {
                result,
                fields: built,
                result_ty: ty.clone(),
            }
        };
        self.builder.push_instr(make, Some(ty.clone()));
        self.builder
            .place_meta_mut()
            .rebuilds
            .insert(result, (base, index));
        (result, ty)
    }

    fn lower_tuple_assignment(
        &mut self,
        base: &AstExpr,
        index: usize,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let place = self.resolve_ast_place_slot_only(base);
        let part = Some(index);
        let root = Self::ast_place_root_name(base).map(str::to_owned);
        let began = part.is_some_and(|i| self.begin_part_write(root.as_deref(), place, i, span));
        let done = self.lower_tuple_assignment_inner(base, index, value_val, span);
        if began {
            self.part_write_recorded = false;
        }
        done
    }

    fn lower_tuple_assignment_inner(
        &mut self,
        base: &AstExpr,
        index: usize,
        value_val: ValueId,
        span: Span,
    ) -> Result<(), LowerError> {
        let (base_val, base_ty) = self.lower_expr(base)?;
        if self.payload_type(&base_ty, index).is_some() {
            let result = self.rebuild_payload(base_val, &base_ty, index, value_val, span);
            return self.store_aggregate_to_base(
                base,
                index,
                result,
                base_ty,
                span,
                "cannot change this payload: it must belong to a variable",
            );
        }
        let elem_types = match &base_ty {
            IrType::Tuple(elems) => elems.clone(),
            _ => {
                return Err(LowerError::rich(
                    "E0124",
                    crate::diagnostics::Diagnostic::error(format!(
                        "`.N` takes an element of a tuple, but this is `{}`",
                        hints::type_name(&base_ty)
                    ))
                    .with_primary_span(span.start.0, span.end.0, None),
                ));
            }
        };
        if index >= elem_types.len() {
            return Err(LowerError::rich(
                "E0125",
                crate::diagnostics::Diagnostic::error(format!(
                    "tuple index {} is out of range: the tuple has {} elements",
                    index,
                    elem_types.len()
                ))
                .with_primary_span(span.start.0, span.end.0, None),
            ));
        }

        let (result, result_ty) = self.rebuild_with(base_val, base_ty, index, value_val);
        self.store_aggregate_to_base(
            base,
            index,
            result,
            result_ty,
            span,
            "cannot assign to this tuple element: the tuple must be a variable",
        )
    }

    fn store_aggregate_to_base(
        &mut self,
        base: &AstExpr,
        place_idx: usize,
        result: ValueId,
        result_ty: IrType,
        span: Span,
        not_var_msg: &str,
    ) -> Result<(), LowerError> {
        match base {
            // `state.field = value` on program state stores the updated record.
            AstExpr::Ident(base_ident)
                if !self.scope.contains_key(&base_ident.name)
                    && self.module.state_slot(&base_ident.name).is_some() =>
            {
                self.state_set(&base_ident.name, result);
                Ok(())
            }
            AstExpr::Ident(base_ident) => {
                let resolved = self.resolve_unqualified_name(&base_ident.name);
                if let Some((cell, _)) = self.cell_vars.get(&resolved).cloned() {
                    self.builder.push_instr(
                        IrInstr::CellStore {
                            cell,
                            value: result,
                        },
                        None,
                    );
                    return Ok(());
                }
                if let Some((cell, IrType::MutRef(_))) = self.load_scope_var(&resolved) {
                    self.builder.push_instr(
                        IrInstr::CellStore {
                            cell,
                            value: result,
                        },
                        None,
                    );
                    return Ok(());
                }
                self.record_assign_place(&base_ident.name, Some(place_idx), result, span);
                self.scope
                    .insert(base_ident.name.clone(), (result, result_ty));
                Ok(())
            }
            AstExpr::Deref { expr: ptr_expr, .. } => {
                let (ptr_val, ptr_ty) = self.lower_expr_keep_ref(ptr_expr)?;
                if !matches!(ptr_ty, IrType::MutRef(_)) {
                    return Err(Self::deref_assign_error(&ptr_ty, span));
                }
                self.builder.push_instr(
                    IrInstr::CellStore {
                        cell: ptr_val,
                        value: result,
                    },
                    None,
                );
                Ok(())
            }
            AstExpr::FieldAccess {
                base: parent_base,
                field: parent_field,
                span: parent_span,
            } => self.lower_field_assignment(parent_base, parent_field, result, *parent_span),
            AstExpr::TupleIndex {
                base: parent_base,
                index: parent_index,
                span: parent_span,
            } => self.lower_tuple_assignment(parent_base, *parent_index, result, *parent_span),
            // `rows[i].n = v`: the updated record goes back into its list or
            // array. Any index with effects was computed before (`pin_indices`).
            AstExpr::Index {
                base: container,
                indices,
                ..
            } if indices.len() == 1 && ast_effect_free(container) => {
                let (cv, ct, mut chain) = self.lower_element_place(container)?;
                let (iv, _) = self.lower_expr(&indices[0])?;
                if !matches!(
                    ct,
                    IrType::List(_) | IrType::Array { .. } | IrType::Slice { .. }
                ) {
                    return Err(not_indexable(&ct, span));
                }
                chain.push((cv, ct, iv));
                self.write_back_element(base, result, chain, span)
            }
            _ => {
                Err(LowerError::rich(
                    "E0128",
                    crate::diagnostics::Diagnostic::error(not_var_msg.to_string())
                        .with_primary_span((span).start.0, (span).end.0, None),
                ))
            }
        }
    }
}

/// Register the program's state variables and generate
/// `def __iris_state_init() -> i64 { name = initial; ...; 0 }`, which gives
/// each its initial value in declaration order.
fn register_program_state(
    ast: &AstModule,
    module: &mut IrModule,
) -> Result<Option<crate::parser::ast::AstFunction>, LowerError> {
    if ast.state_vars.is_empty() {
        return Ok(None);
    }
    for var in &ast.state_vars {
        if module.state_slot(&var.name.name).is_some() {
            return Err(LowerError::DuplicateFunction {
                name: var.name.name.clone(),
                span: var.name.span,
            });
        }
        let ty = lower_type_with_structs(&var.ty, module)?;
        module.state_vars.push((var.name.name.clone(), ty));
    }
    let template = format!("def {}() -> i64 {{ 0 }}", crate::ir::module::STATE_INIT_FN);
    let (mut parsed, errors) = crate::compile_with_recovery(&template);
    if !errors.is_empty() || parsed.functions.is_empty() {
        return Err(LowerError::rich(
            "E0900",
            crate::diagnostics::Diagnostic::error(
                "internal compiler error: the program state initializer did not parse".to_string(),
            )
            .with_primary_span(
                (ast.state_vars[0].span).start.0,
                (ast.state_vars[0].span).end.0,
                None,
            ),
        ));
    }
    let mut function = parsed.functions.remove(0);
    function.body.stmts = ast
        .state_vars
        .iter()
        .map(|var| AstStmt::Assign {
            target: Box::new(AstExpr::Ident(var.name.clone())),
            op: None,
            value: Box::new(var.init.clone()),
            span: var.span,
        })
        .collect();
    Ok(Some(function))
}

/// Name prefix of the poll function generated for each `async def`.
pub(crate) const ASYNC_POLL_PREFIX: &str = "__poll_";
/// Attribute marking an `async def` body being lowered as a poll function.
pub(crate) const ASYNC_POLL_ATTR: &str = "__async_poll";
/// The poll function's single parameter: the running task.
pub(super) const ASYNC_TASK_PARAM: &str = "__task";

/// Whether an array with elements `elem` can become a list of `want`: the
/// same element type, an element type still to be inferred, or arrays that
/// can each become a list of `want`'s elements (#168).
fn array_fits_list(elem: &IrType, want: &IrType) -> bool {
    if elem == want || matches!(want, IrType::Infer) {
        return true;
    }
    match (elem, want) {
        (IrType::Array { elem: inner, .. }, IrType::List(w)) => array_fits_list(inner, w),
        _ => false,
    }
}

/// The list type `array_into_list` makes from an array of `elem` where a list
/// of `want` is expected.
fn list_ty_for_array(elem: &IrType, want: &IrType) -> IrType {
    match (elem, want) {
        (IrType::Array { elem: inner, .. }, IrType::List(w)) if array_fits_list(inner, w) => {
            IrType::List(Box::new(list_ty_for_array(inner, w)))
        }
        _ => IrType::List(Box::new(elem.clone())),
    }
}
