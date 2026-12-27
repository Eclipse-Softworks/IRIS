//! What each runtime builtin takes (known-issues #161).
//!
//! A runtime builtin (`runtime_builtin`) is lowered to a call of a C runtime
//! function, and native code passes each argument with its own type: nothing
//! converts it to the type the C function reads. Before this table the
//! checker and lowering accepted any arguments for 150 of them, so
//! `regex_find_all(1, 2)` compiled and crashed natively (an access
//! violation) while the interpreter printed `0`, and `term_set_color("red")`
//! printed garbage natively and panicked the interpreter.
//!
//! The table gives each builtin's parameters as IRIS types, from the C
//! prototypes in `src/runtime/iris_runtime.h` (cross-checked against the
//! interpreter's arms in `src/interp/mod.rs`). Both the checker
//! (`typeck.rs`) and lowering (`calls.rs`) judge a call by it, so the two
//! agree. A builtin missing from the table takes a variable number of
//! arguments of any kind or is checked by its own rule.

use crate::diagnostics::Diagnostic;
use crate::ir::types::{DType, IrType};
use crate::parser::lexer::Span;

/// One parameter of a runtime builtin, as the C function reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RtParam {
    /// `int64_t` (also a handle: a file, socket, library or FFI cell).
    I64,
    /// `double`.
    F64,
    /// `const char*`.
    Str,
    /// A bit set: an `IrisList*` of `i64` words.
    IntList,
    /// An `IrisList*` of any element (`dtensor`'s data and shape).
    List,
    /// An `IrisChannel*`.
    Chan,
    /// A task handle.
    Task,
    /// An `IrisWeakRef*`.
    Weak,
    /// An `IrisTensor*`.
    Tensor,
    /// One `int64_t` slot of a foreign call: a number, a `bool` or a string's
    /// address. Anything else is a pointer into the runtime.
    Word,
    /// A number of any width.
    Num,
    /// `f64` or `f32`.
    Float,
    /// A whole number of any width, or a `bool`.
    IntOrBool,
    /// A list or a fixed array.
    Elements,
    /// What `sparsify` gives.
    Sparse,
    /// A task group.
    Group,
    /// A closure or function.
    Function,
    /// Any value.
    Any,
}

impl RtParam {
    /// The parameter's type as a signature shows it.
    pub(crate) fn shown(self) -> &'static str {
        match self {
            RtParam::I64 => "i64",
            RtParam::F64 => "f64",
            RtParam::Str => "str",
            RtParam::IntList => "list<i64>",
            RtParam::List => "list<T>",
            RtParam::Chan => "chan<T>",
            RtParam::Task => "task<T>",
            RtParam::Weak => "weak_ref<T>",
            RtParam::Tensor => "tensor<f32, [N]>",
            RtParam::Word => "number, bool or str",
            RtParam::Num => "i64` or `f64",
            RtParam::Float => "f64",
            RtParam::IntOrBool => "i64",
            RtParam::Elements => "list<T>",
            RtParam::Sparse => "sparse<T>",
            RtParam::Group => "task_group",
            RtParam::Function => "|T| -> T",
            RtParam::Any => "any value",
        }
    }

    /// Whether an argument of type `ty` can be passed. A type not yet known
    /// is not judged here: the checker fixes it, or E0207 reports it.
    pub(crate) fn fits(self, ty: &IrType) -> bool {
        let ty = match ty {
            IrType::MutRef(inner) => inner.as_ref(),
            t => t,
        };
        if unknown(ty) {
            return true;
        }
        match self {
            RtParam::I64 => *ty == IrType::Scalar(DType::I64),
            RtParam::F64 => *ty == IrType::Scalar(DType::F64),
            RtParam::Str => *ty == IrType::Str,
            RtParam::IntList => match ty {
                IrType::List(e) => **e == IrType::Scalar(DType::I64) || unknown(e),
                _ => false,
            },
            RtParam::List => matches!(ty, IrType::List(_)),
            RtParam::Chan => matches!(ty, IrType::Chan(_)),
            RtParam::Task => matches!(ty, IrType::Task(_)),
            RtParam::Weak => matches!(ty, IrType::WeakRef(_)),
            RtParam::Tensor => matches!(ty, IrType::Tensor { .. }),
            RtParam::Word => matches!(ty, IrType::Scalar(_) | IrType::Str),
            // A number being differentiated is a number.
            RtParam::Num => match ty {
                IrType::Scalar(d) => *d != DType::Bool,
                _ => matches!(ty, IrType::Grad(_) | IrType::TapeRef),
            },
            RtParam::Float => match ty {
                IrType::Scalar(d) => d.is_float(),
                _ => matches!(ty, IrType::Grad(_) | IrType::TapeRef),
            },
            RtParam::IntOrBool => matches!(ty, IrType::Scalar(d) if !d.is_float()),
            RtParam::Elements => matches!(
                ty,
                IrType::List(_)
                    | IrType::Array { .. }
                    | IrType::Slice { .. }
                    | IrType::Tensor { .. }
            ),
            RtParam::Sparse => matches!(ty, IrType::Sparse(_)),
            RtParam::Group => matches!(ty, IrType::TaskGroup),
            RtParam::Function => matches!(ty, IrType::Fn { .. }),
            RtParam::Any => true,
        }
    }
}

fn unknown(t: &IrType) -> bool {
    matches!(
        t,
        IrType::Infer | IrType::TypeParam(_) | IrType::HktApp { .. }
    ) || matches!(t, IrType::Struct { name, .. } if name.is_empty())
}

/// A runtime builtin's parameters. The last `params.len() - required` may
/// be left out; lowering passes `""` or `0` for them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RtSig {
    pub params: &'static [(&'static str, RtParam)],
    pub required: usize,
    /// What each argument after `params` is, for a builtin that takes any
    /// number of them.
    pub rest: Option<RtParam>,
}

impl RtSig {
    const fn all(params: &'static [(&'static str, RtParam)]) -> Self {
        RtSig {
            params,
            required: params.len(),
            rest: None,
        }
    }

    const fn and_more(params: &'static [(&'static str, RtParam)], rest: RtParam) -> Self {
        RtSig {
            params,
            required: params.len(),
            rest: Some(rest),
        }
    }

    /// What argument `i` must be; `None` for one too many.
    pub(crate) fn param(&self, i: usize) -> Option<RtParam> {
        self.params.get(i).map(|(_, p)| *p).or(self.rest)
    }

    /// Whether a call may give `n` arguments.
    pub(crate) fn takes(&self, n: usize) -> bool {
        n >= self.required && (n <= self.params.len() || self.rest.is_some())
    }
}

/// The parameters of the runtime builtin `name` (its IRIS name), or `None`
/// for one that takes a variable number of arguments or has its own rule.
pub(crate) fn runtime_builtin_params(name: &str) -> Option<RtSig> {
    use RtParam::*;
    const NONE: &[(&str, RtParam)] = &[];
    const S: &[(&str, RtParam)] = &[("s", Str)];
    const PATH: &[(&str, RtParam)] = &[("path", Str)];
    const CODE: &[(&str, RtParam)] = &[("code", Str)];
    const PATTERN_TEXT: &[(&str, RtParam)] = &[("pattern", Str), ("text", Str)];
    const PATTERN_TEXT_REPLACEMENT: &[(&str, RtParam)] =
        &[("pattern", Str), ("text", Str), ("replacement", Str)];
    const URL_BODY: &[(&str, RtParam)] = &[("url", Str), ("body", Str)];
    const CELL: &[(&str, RtParam)] = &[("cell", I64)];
    const CELL_INDEX: &[(&str, RtParam)] = &[("cell", I64), ("index", I64)];
    const CELL_INDEX_I64: &[(&str, RtParam)] = &[("cell", I64), ("index", I64), ("value", I64)];
    const CELL_INDEX_F64: &[(&str, RtParam)] = &[("cell", I64), ("index", I64), ("value", F64)];
    const ID: &[(&str, RtParam)] = &[("id", I64)];
    const SOCKET: &[(&str, RtParam)] = &[("socket", I64)];
    const TASK: &[(&str, RtParam)] = &[("t", Task)];
    const BITS_POS: &[(&str, RtParam)] = &[("bs", IntList), ("pos", I64)];
    const TENSOR: &[(&str, RtParam)] = &[("x", Tensor)];
    const TENSORS: &[(&str, RtParam)] = &[("a", Tensor), ("b", Tensor)];
    let sig = match name {
        "datetime_now"
        | "datetime_timestamp"
        | "cwd"
        | "db_error"
        | "random"
        | "random_seed"
        | "thread_count"
        | "clock_us"
        | "python_version"
        | "pid"
        | "uuid"
        | "ed25519_keypair"
        | "math_pi"
        | "math_e"
        | "math_inf"
        | "read_key"
        | "term_clear"
        | "term_reset"
        | "term_rows"
        | "term_cols"
        | "gc_stats"
        | "gc_collect"
        | "async_yield"
        | "transaction_begin"
        | "transaction_commit"
        | "transaction_rollback"
        | "transaction_depth" => RtSig::all(NONE),

        "hash" | "base64_encode" | "base64_decode" | "sha256" | "hex_encode" | "hex_decode"
        | "str_bytes" | "str_chars" | "str_reverse" => RtSig::all(S),
        "char_at" => RtSig::all(&[("s", Str), ("index", I64)]),
        "str_count" => RtSig::all(&[("s", Str), ("part", Str)]),
        "json_stringify" => RtSig::all(&[("value", Any)]),
        "deque_new" | "iris_reflection_available" | "reflect_available" => RtSig::all(NONE),
        "deque_len" | "deque_front" | "deque_back" | "deque_pop_front" | "deque_pop_back" => {
            RtSig::all(&[("dq", List)])
        }
        "deque_push_front" | "deque_push_back" => RtSig::all(&[("dq", List), ("value", Any)]),
        "list_dir" | "mkdir" | "remove_file" | "ffi_open" | "rust_lib_open" | "file_read_bytes" => {
            RtSig::all(PATH)
        }
        "python_eval" | "reflect_eval" | "reflect_eval_i64" | "reflect_validate" | "iris_eval"
        | "iris_eval_i64" | "iris_validate" => RtSig::all(CODE),
        "http_get" => RtSig::all(&[("url", Str)]),
        "python_exec" => RtSig::all(&[("code_or_path", Str)]),
        "env_get" => RtSig::all(&[("key", Str)]),
        "exec_cmd" => RtSig::all(&[("cmd", Str)]),
        "datetime_format" => RtSig::all(&[("fmt", Str)]),
        "read_password" => RtSig {
            params: &[("prompt", Str)],
            required: 0,
            rest: None,
        },

        "iris_input_bytes" => RtSig::all(NONE),
        "iris_output_bytes" | "iris_bytes_text" => RtSig::all(&[("bytes", List)]),
        "iris_text_bytes" => RtSig::all(&[("text", Str)]),
        "iris_fmt_fixed" => RtSig::all(&[("x", F64), ("decimals", I64)]),
        "iris_fmt_pad" => RtSig::all(&[("s", Str), ("width", I64), ("side", I64)]),
        "str_pad_left" | "str_pad_right" => RtSig::all(&[("s", Str), ("width", I64), ("pad", Str)]),
        "regex_match" | "regex_find_all" => RtSig::all(PATTERN_TEXT),
        "regex_replace" | "regex_replace_all" => RtSig::all(PATTERN_TEXT_REPLACEMENT),
        "http_post" | "http_post_json" => RtSig::all(URL_BODY),
        "http_request" => RtSig {
            params: &[("method", Str), ("url", Str), ("body", Str)],
            required: 2,
            rest: None,
        },
        "path_join" => RtSig::all(&[("a", Str), ("b", Str)]),
        "env_set" => RtSig::all(&[("key", Str), ("val", Str)]),
        "file_open" => RtSig::all(&[("path", Str), ("mode", Str)]),
        "python_call" => RtSig::all(&[("module", Str), ("func", Str), ("arg", Str)]),
        "hmac_sha256" => RtSig::all(&[("key", Str), ("data", Str)]),
        "hmac_sha256_verify" => RtSig::all(&[("key", Str), ("data", Str), ("sig_hex", Str)]),
        "hkdf_sha256" => {
            RtSig::all(&[("ikm", Str), ("salt", Str), ("info", Str), ("out_len", I64)])
        }
        "chacha20_poly1305_seal" => RtSig::all(&[
            ("key_hex", Str),
            ("nonce_hex", Str),
            ("aad", Str),
            ("plaintext", Str),
        ]),
        "chacha20_poly1305_open" => RtSig::all(&[
            ("key_hex", Str),
            ("nonce_hex", Str),
            ("aad", Str),
            ("ct_and_tag_hex", Str),
        ]),
        "ed25519_sign" => RtSig::all(&[("seed_hex", Str), ("message", Str)]),
        "ed25519_verify" => RtSig::all(&[("pub_hex", Str), ("message", Str), ("sig_hex", Str)]),

        "seed" => RtSig::all(&[("n", I64)]),
        "timeout" | "async_sleep" => RtSig::all(&[("ms", I64)]),
        "exit_code" => RtSig::all(&[("code", I64)]),
        "csprng_hex" => RtSig::all(&[("num_bytes", I64)]),
        "file_close" | "ffi_close" => RtSig::all(&[("handle", I64)]),
        "term_show_cursor" => RtSig::all(&[("show", I64)]),
        "udp_open" => RtSig::all(&[("port", I64)]),
        "udp_recv" | "udp_close" => RtSig::all(ID),
        "async_readable" | "async_writable" => RtSig::all(SOCKET),
        "ffi_out_new" => RtSig::all(&[("nbytes", I64)]),
        "ffi_out_free" | "ffi_out_len" | "ffi_out_get_str" => RtSig::all(CELL),
        "bitset_new" => RtSig {
            params: &[("nbits", I64)],
            required: 0,
            rest: None,
        },
        "random_range" => RtSig::all(&[("lo", I64), ("hi", I64)]),
        "term_cursor" => RtSig::all(&[("row", I64), ("col", I64)]),
        "term_set_color" => RtSig::all(&[("fg", I64), ("bg", I64)]),
        "file_read" => RtSig::all(&[("handle", I64), ("bytes", I64)]),
        "file_write" => RtSig::all(&[("handle", I64), ("data", Str)]),
        "udp_send" => RtSig::all(&[("id", I64), ("addr_port", Str)]),
        "ffi_call" | "ffi_has" => RtSig::all(&[("handle", I64), ("name", Str)]),
        "ffi_call_cell" => RtSig::all(&[
            ("handle", I64),
            ("name", Str),
            ("cell", I64),
            ("count", I64),
            ("reals", I64),
            ("gives", I64),
        ]),
        "ffi_call_i64" | "ffi_call_f64" | "ffi_call_str" | "ffi_call_void" | "ffi_call_args"
        | "rust_call_i64" | "rust_call_f64" | "rust_call_void" => {
            RtSig::and_more(&[("handle", I64), ("name", Str)], Word)
        }
        "select" => RtSig::and_more(&[("ch", Chan)], Chan),
        "tcp_connect_async" => RtSig::all(&[("host", Str), ("port", I64)]),
        "tcp_write_async" => RtSig::all(&[("conn", I64), ("data", Str)]),
        "http_get_async" => RtSig::all(&[("url", Str)]),
        "ffi_out_get_f64" | "ffi_out_get_i64" | "ffi_out_get_i32" | "ffi_out_get_f32" => {
            RtSig::all(CELL_INDEX)
        }
        "ffi_out_get_u8" => RtSig::all(&[("cell", I64), ("byte_offset", I64)]),
        "ffi_out_get_str_range" => {
            RtSig::all(&[("cell", I64), ("byte_offset", I64), ("byte_len", I64)])
        }
        "ffi_out_set_i64" | "ffi_out_set_i32" => RtSig::all(CELL_INDEX_I64),
        "ffi_out_set_f64" | "ffi_out_set_f32" => RtSig::all(CELL_INDEX_F64),
        "ffi_out_set_u8" => RtSig::all(&[("cell", I64), ("byte_offset", I64), ("value", I64)]),
        "ffi_out_write_bytes" => RtSig::all(&[("cell", I64), ("byte_offset", I64), ("data", Str)]),

        "is_nan" | "is_inf" => RtSig::all(&[("x", F64)]),
        "chan_len" => RtSig::all(&[("ch", Chan)]),
        "task_done" | "task_cancel" | "task_cancelled" => RtSig::all(TASK),
        "weak_alive" => RtSig::all(&[("w", Weak)]),
        "bitset_set" | "bitset_get" | "bitset_clear" => RtSig::all(BITS_POS),
        "bitset_count" => RtSig::all(&[("bs", IntList)]),
        "dtensor" => RtSig::all(&[("data", List), ("shape", List)]),
        "dtensor_tape" | "dtensor_relu" | "dtensor_sigmoid" | "dtensor_tanh" | "dtensor_sum"
        | "dtensor_grad" | "dtensor_item" | "dtensor_to_list" => RtSig::all(TENSOR),
        "dtensor_backward" => RtSig::all(&[("loss", Tensor)]),
        "dtensor_add" | "dtensor_sub" | "dtensor_mul" | "dtensor_div" | "dtensor_matmul" => {
            RtSig::all(TENSORS)
        }
        _ => return None,
    };
    Some(sig)
}

/// `name(a: str, b: i64) -> str`, for notes.
pub(crate) fn runtime_signature(name: &str, sig: &RtSig, ret: &IrType) -> String {
    let mut params: Vec<String> = sig
        .params
        .iter()
        .enumerate()
        .map(|(i, (p, k))| {
            let optional = if i >= sig.required { "?" } else { "" };
            format!("{p}{optional}: {}", k.shown())
        })
        .collect();
    if let Some(rest) = sig.rest {
        params.push(format!("...: {}", rest.shown()));
    }
    let ret = crate::lower::hints::type_name(ret)
        .replace('%', "")
        .replace("enum.", "");
    format!("{name}({}) -> {ret}", params.join(", "))
}

/// E0109: `name` was given `given` arguments.
pub(crate) fn runtime_arity_diag(
    name: &str,
    sig: &RtSig,
    ret: &IrType,
    given: usize,
    span: Span,
) -> Diagnostic {
    let plural = |n: usize| if n == 1 { "argument" } else { "arguments" };
    let max = sig.params.len();
    let takes = if sig.rest.is_some() {
        format!("{} or more arguments", sig.required)
    } else if sig.required == max {
        format!("{max} {}", plural(max))
    } else {
        format!("{} to {max} arguments", sig.required)
    };
    let were = if given == 1 { "was" } else { "were" };
    Diagnostic::error(format!("`{name}` takes {takes} but {given} {were} given"))
        .with_code("E0109")
        .with_primary_span(span.start.0, span.end.0, None)
        .with_note(format!(
            "declared as `{}`",
            runtime_signature(name, sig, ret)
        ))
}

/// The first argument `name` cannot take, as lowering judges it (the
/// checker reports the same through its own unification): E0110, or E0109
/// for the wrong count.
pub(crate) fn runtime_arg_diag(
    name: &str,
    sig: &RtSig,
    ret: &IrType,
    args: &[(IrType, Span)],
    call: Span,
) -> Option<Diagnostic> {
    if !sig.takes(args.len()) {
        return Some(runtime_arity_diag(name, sig, ret, args.len(), call));
    }
    let shown = |t: &IrType| {
        crate::lower::hints::type_name(t)
            .replace('%', "")
            .replace("enum.", "")
    };
    let ((ty, span), (_, want)) = args
        .iter()
        .enumerate()
        .filter_map(|(i, arg)| Some((arg, ((), sig.param(i)?))))
        .find(|((ty, _), (_, want))| !want.fits(ty))?;
    Some(
        Diagnostic::error(format!(
            "this argument is `{}`, but the parameter is `{}`",
            shown(ty),
            want.shown()
        ))
        .with_code("E0110")
        .with_primary_span(span.start.0, span.end.0, None)
        .with_note(format!(
            "declared as `{}`",
            runtime_signature(name, sig, ret)
        )),
    )
}

/// What `type_of(x)` gives for a value of type `ty`, the same on both
/// backends because it is decided when compiling.
pub(crate) fn type_of_name(ty: &IrType) -> String {
    match ty {
        IrType::Scalar(d) => d.to_string(),
        IrType::Str => "str".into(),
        IrType::List(_) => "list".into(),
        IrType::Map(..) => "map".into(),
        IrType::Option(_) => "option".into(),
        IrType::ResultType(..) => "result".into(),
        IrType::Tuple(ts) if ts.is_empty() => "unit".into(),
        IrType::Tuple(_) => "tuple".into(),
        IrType::Struct { .. } => "struct".into(),
        IrType::Enum { .. } => "enum".into(),
        IrType::Array { .. } => "array".into(),
        IrType::Slice { .. } => "slice".into(),
        IrType::Tensor { .. } => "tensor".into(),
        IrType::Fn { .. } => "closure".into(),
        IrType::Chan(_) => "chan".into(),
        IrType::Task(_) => "task".into(),
        IrType::TaskGroup => "task_group".into(),
        IrType::Atomic(_) => "atomic".into(),
        IrType::Mutex(_) => "mutex".into(),
        IrType::Grad(_) => "grad".into(),
        IrType::Sparse(_) => "sparse".into(),
        IrType::WeakRef(_) => "weak_ref".into(),
        IrType::MutRef(inner) => type_of_name(inner),
        IrType::TapeRef => "tape_node".into(),
        IrType::TraitObject { .. } => "trait_object".into(),
        _ => "unknown".into(),
    }
}
