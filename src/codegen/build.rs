//! Native binary build pipeline for IRIS.
//!
//! Phase 54 — takes an `IrModule`, emits LLVM IR text, writes the embedded C
//! runtime to a temp dir, and invokes `clang` + `lld` to produce a native
//! executable.  **No GCC installation is required** — only LLVM/clang (with
//! the bundled `ld.lld`) and MinGW sysroot headers + libraries.
//!
//! Build steps
//! -----------
//! 1. Emit LLVM IR from the module via `emit_llvm_ir`.
//! 2. Write `module.ll` to `$TMPDIR/iris_build_<PID>/`.
//! 3. Write the embedded `iris_runtime.h` + `iris_runtime.c` to the same dir.
//! 4. `clang -target x86_64-w64-windows-gnu -O2 -c iris_runtime.c -o iris_runtime.o`
//! 5. `clang -target x86_64-w64-windows-gnu -O2 -c module.ll -o module.o`
//! 6. `clang -target x86_64-w64-windows-gnu -fuse-ld=lld module.o iris_runtime.o -o <output> -lm -lpthread`
//! 7. Return the path to the output binary.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::CodegenError;
use crate::ir::module::IrModule;

/// Controls how native builds link ML runtime backends (ONNX/TF/BLAS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MlLinkMode {
    /// Portable default: resolve ML backends dynamically at runtime via `dlopen`.
    #[default]
    DynamicDlopen,
    /// Opt-in compile-time direct linking (`IRIS_ML_STATIC_LINK=1`) for LTO/static builds.
    StaticDirect,
}

impl MlLinkMode {
    /// Reads `IRIS_ML_STATIC_LINK` from the environment.
    pub fn from_env() -> Self {
        Self::from_flag(std::env::var("IRIS_ML_STATIC_LINK").ok().as_deref())
    }

    /// Parses an explicit flag value (`"1"` / `"true"` -> [`Self::StaticDirect`]).
    pub fn from_flag(val: Option<&str>) -> Self {
        match val {
            Some(v) if v == "1" || v.eq_ignore_ascii_case("true") => Self::StaticDirect,
            _ => Self::DynamicDlopen,
        }
    }
}

/// Helper: convert a Path to &str, returning a descriptive error on non-UTF8 paths.
fn path_str(p: &Path) -> Result<&str, CodegenError> {
    p.to_str().ok_or_else(|| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("path contains non-UTF8 characters: {}", p.display()),
    })
}

// ---------------------------------------------------------------------------
// Embedded runtime sources (compiled into the IRIS Rust binary itself)
// ---------------------------------------------------------------------------

/// The C runtime header, embedded at compile time.
/// (updated: added time/OS, struct/tuple/closure fallback helpers)
pub const RUNTIME_H_SRC: &str = include_str!("../runtime/iris_runtime.h");

/// The C runtime implementation, embedded at compile time.
/// (updated: added iris_now_ms, iris_sleep_ms, iris_make_struct, iris_get_field,
///  iris_make_tuple, iris_get_element, iris_make_closure, etc.)
pub const RUNTIME_C_SRC: &str = include_str!("../runtime/iris_runtime.c");

/// Native ML backend shims used by generated IRIS binaries.
pub const ONNX_SHIM_H_SRC: &str = include_str!("../runtime/onnx_shim.h");
pub const ONNX_SHIM_C_SRC: &str = include_str!("../runtime/onnx_shim.c");
pub const TF_SHIM_C_SRC: &str = include_str!("../runtime/tf_shim.c");
pub const PYTORCH_SHIM_CPP_SRC: &str = include_str!("../runtime/pytorch_shim.cpp");

/// Lazy runtime loader for the ML backends. Lets the shims compile with no ML
/// SDK installed — the shared libraries are resolved via dlopen on first use.
pub const ML_DYNLOAD_H_SRC: &str = include_str!("../runtime/iris_ml_dynload.h");

/// Modular C runtime extensions included by `iris_runtime.c`.
pub const EXT_RUNTIME_H_SRC: &str = include_str!("../runtime/iris_ext_runtime.h");
/// Modular native cryptography primitives included by `iris_ext_runtime.h`.
pub const CRYPTO_ED25519_H_SRC: &str = include_str!("../runtime/iris_crypto_ed25519.h");
/// Unicode letter case, included by `iris_runtime.c`.
const CASE_INC_SRC: &str = include_str!("../runtime/iris_case.inc");

// Prebuilt runtime objects embedded by the top-level build script. Defines
// `PrebuiltRuntime`, `RUNTIME_SOURCES_HASH` and `PREBUILT_RUNTIMES`. When a set
// is present for the target triple we skip the C compiler entirely.
include!(concat!(env!("OUT_DIR"), "/prebuilt_runtime.rs"));

/// Look up prebuilt runtime objects for `triple`, if this compiler embeds any.
///
/// The build script only emits entries whose recorded source hash matches the
/// current C sources, so anything returned here is known to be up to date.
fn find_prebuilt_runtime(triple: &str) -> Option<&'static PrebuiltRuntime> {
    PREBUILT_RUNTIMES.iter().find(|p| p.triple == triple)
}

/// Vendored ONNX Runtime C API header (MIT, Microsoft). Supplies the ABI layout
/// only; it creates no link-time dependency. See src/runtime/vendor/README.md.
pub const ONNXRUNTIME_C_API_H_SRC: &str = include_str!("../runtime/vendor/onnxruntime_c_api.h");

/// ML compute kernels header — convolution, pooling, losses, optimizers, etc.
pub const ML_KERNELS_H_SRC: &str = include_str!("../runtime/iris_ml_kernels.h");
/// ML compute kernels implementation.
pub const ML_KERNELS_C_SRC: &str = include_str!("../runtime/iris_ml_kernels.c");

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Compile an `IrModule` to a native executable.
///
/// `output_path` is the desired path for the final binary (e.g. `"./a.out"`).
///
/// Returns the `PathBuf` of the output binary on success, or a `CodegenError`
/// if no compiler can be found or any compilation/link step fails.
/// Additional platform linking options for standalone executables and GUI apps.
#[derive(Debug, Clone, Default)]
pub struct NativeBuildOptions {
    /// On Windows, set PE Subsystem to Windows GUI (`2`) instead of Console (`3`).
    pub gui_subsystem: bool,
    /// Extra native object or COFF resource files (`.o` / `.res`) linked into the executable.
    pub extra_objects: Vec<PathBuf>,
    /// Shared-library runtime search paths (`-rpath` on Linux/macOS).
    pub rpaths: Vec<String>,
    pub code: ProgramCode,
}

/// How much of a module becomes machine code, and at what cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProgramCode {
    /// Every function: others may call them by name.
    #[default]
    All,
    /// What `main` can reach.
    Reached,
    /// The same, in parts that are compiled at the same time and kept for
    /// the next build. For a program that is started right away.
    InParts,
}

/// Requires at least one zero-argument function (preferably named `main`) as the entry point.
pub fn build_binary(module: &IrModule, output_path: &Path) -> Result<PathBuf, CodegenError> {
    build_binary_with_target(module, output_path, None)
}

/// Like `build_binary` but overrides the LLVM/clang target triple.
pub fn build_binary_with_target(
    module: &IrModule,
    output_path: &Path,
    target: Option<&str>,
) -> Result<PathBuf, CodegenError> {
    build_binary_with_security(
        module,
        output_path,
        target,
        &crate::security::get_security_policy(),
    )
}

/// Like `build_binary_with_target` but validates and embeds an explicit `SecurityPolicy`
/// into the compiled binary's `@main` prologue.
pub fn build_binary_with_security(
    module: &IrModule,
    output_path: &Path,
    target: Option<&str>,
    policy: &crate::security::SecurityPolicy,
) -> Result<PathBuf, CodegenError> {
    build_binary_with_security_and_options(
        module,
        output_path,
        target,
        policy,
        &NativeBuildOptions::default(),
    )
}

/// Build a native binary using extra subsystem, resource object, and rpath options.
pub fn build_binary_with_options(
    module: &IrModule,
    output_path: &Path,
    target: Option<&str>,
    opts: &NativeBuildOptions,
) -> Result<PathBuf, CodegenError> {
    build_binary_with_security_and_options(
        module,
        output_path,
        target,
        &crate::security::get_security_policy(),
        opts,
    )
}

/// Like `build_binary_with_security` with explicit [`NativeBuildOptions`].
pub fn build_binary_with_security_and_options(
    module: &IrModule,
    output_path: &Path,
    target: Option<&str>,
    policy: &crate::security::SecurityPolicy,
    opts: &NativeBuildOptions,
) -> Result<PathBuf, CodegenError> {
    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    let llvm_ir =
        crate::codegen::llvm_ir::emit_llvm_ir_for_binary_with_security(module, target, policy)?;
    build_binary_impl_with_options(llvm_ir, output_path, target, link_libs, false, false, opts)
}

/// Build a native executable whose `main` performs `calls` and prints one
/// exact `i64` line per call (see `llvm_ir::emit_llvm_ir_for_harness`). Used
/// to validate evolution candidates natively inside the worker sandbox.
pub fn build_harness_binary(
    module: &IrModule,
    calls: &[crate::codegen::llvm_ir::HarnessCall],
    output_path: &Path,
) -> Result<PathBuf, CodegenError> {
    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    // Self-contained: the harness runs inside the worker sandbox, which cannot
    // load optional DLLs from elsewhere (a machine-wide OpenBLAS made every
    // sandboxed run fail with STATUS_DLL_NOT_FOUND), and scalar policies
    // never need them.
    build_binary_impl_with(
        crate::codegen::llvm_ir::emit_llvm_ir_for_harness(module, calls)?,
        output_path,
        None,
        link_libs,
        false,
        true,
    )
}

/// Build an out-of-process self-contained live execution worker binary for
/// `module` + `manifest`. The worker reads length-framed JSON requests on
/// binary `stdin`, runs gateways via `iris_call_trapped`, and writes replies on
/// binary `stdout`.
pub fn build_live_worker_binary(
    module: &IrModule,
    manifest: &crate::evolution::manifest::ProgramManifest,
    output_path: &Path,
) -> Result<PathBuf, CodegenError> {
    let worker_c = generate_live_worker_c(module, manifest)?;
    let llvm_ir = crate::codegen::llvm_ir::emit_llvm_ir_for_live_worker(module)?;
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!(
        "iris_live_worker_{}_{}",
        std::process::id(),
        now_nanos
    ));
    std::fs::create_dir_all(&tmp).map_err(CodegenError::Io)?;
    let _guard = BuildDirGuard(tmp.clone());

    let c_path = tmp.join("iris_live_worker.c");
    std::fs::write(tmp.join("iris_runtime.h"), RUNTIME_H_SRC).map_err(CodegenError::Io)?;
    std::fs::write(&c_path, &worker_c).map_err(CodegenError::Io)?;

    let resolved_target = resolve_target_triple(None);
    let clang = find_clang();
    let worker_obj = tmp.join("iris_live_worker.o");
    let mut cmd = Command::new(&clang);
    configure_bundled_llvm_env(&mut cmd, &clang);
    cmd.args(["-target", &resolved_target]);
    if resolved_target.contains("apple") {
        if let Some(sdk) = macos_sdk_path() {
            cmd.args(["-isysroot", &sdk]);
        }
    }
    cmd.args([
        "-O2",
        "-c",
        path_str(&c_path)?,
        "-o",
        path_str(&worker_obj)?,
        "-I",
        path_str(&tmp)?,
        "-Wno-pragma-pack",
        "-Wno-deprecated-declarations",
    ]);
    if !resolved_target.contains("msvc") {
        cmd.args(["-ffunction-sections", "-fdata-sections"]);
    }
    if resolved_target.contains("windows") && !resolved_target.contains("msvc") {
        if let Some(inc) = msys2_ucrt64_include() {
            cmd.arg("-I").arg(inc);
        }
    }
    let out = cmd.output().map_err(|e| CodegenError::ToolchainMissing {
        detail: format!("clang '{clang}' could not compile live worker C shim: {e}"),
    })?;
    if !out.status.success() {
        return Err(CodegenError::Unsupported {
            backend: "live-worker".into(),
            detail: format!(
                "compiling iris_live_worker.c failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            ),
        });
    }

    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    let opts = NativeBuildOptions {
        extra_objects: vec![worker_obj],
        ..Default::default()
    };
    build_binary_impl_with_options(llvm_ir, output_path, None, link_libs, false, true, &opts)
}

fn generate_live_worker_c(
    module: &IrModule,
    manifest: &crate::evolution::manifest::ProgramManifest,
) -> Result<String, CodegenError> {
    use crate::evolution::manifest::HostAbi;
    use crate::ir::types::{DType, IrType};
    use std::fmt::Write as _;

    let mut c = String::from(
        r#"#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
#include <fcntl.h>
#include <io.h>
#endif
#include "iris_runtime.h"

#define LIVE_MAX_FRAME (1024 * 1024)
#define IRIS_RC_STR 1
#define IRIS_RC_LIST 2

typedef struct {
    char* data;
    size_t len;
    size_t cap;
} WBuf;

static void wbuf_reserve(WBuf* b, size_t extra) {
    if (b->len + extra + 1 <= b->cap) return;
    size_t ncap = b->cap ? b->cap * 2 : 256;
    while (ncap < b->len + extra + 1) ncap *= 2;
    b->data = (char*)realloc(b->data, ncap);
    b->cap = ncap;
}

static void wbuf_append(WBuf* b, const char* s, size_t n) {
    wbuf_reserve(b, n);
    if (n > 0) memcpy(b->data + b->len, s, n);
    b->len += n;
    b->data[b->len] = '\0';
}

static void wbuf_cstr(WBuf* b, const char* s) {
    if (s) wbuf_append(b, s, strlen(s));
}

static void wbuf_json_str(WBuf* b, const char* s, size_t n) {
    static const char HEX[] = "0123456789abcdef";
    wbuf_append(b, "\"", 1);
    for (size_t i = 0; i < n; i++) {
        unsigned char ch = (unsigned char)s[i];
        if (ch == '"') wbuf_append(b, "\\\"", 2);
        else if (ch == '\\') wbuf_append(b, "\\\\", 2);
        else if (ch == '\n') wbuf_append(b, "\\n", 2);
        else if (ch == '\r') wbuf_append(b, "\\r", 2);
        else if (ch == '\t') wbuf_append(b, "\\t", 2);
        else if (ch < 0x20) {
            char esc[7];
            esc[0] = '\\'; esc[1] = 'u'; esc[2] = '0'; esc[3] = '0';
            esc[4] = HEX[(ch >> 4) & 0xF];
            esc[5] = HEX[ch & 0xF];
            esc[6] = '\0';
            wbuf_append(b, esc, 6);
        } else {
            wbuf_append(b, (const char*)&ch, 1);
        }
    }
    wbuf_append(b, "\"", 1);
}

static int hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static uint8_t* hex_decode_bytes(const char* hex, size_t hex_len, size_t* out_len) {
    if (hex_len % 2 != 0) return NULL;
    size_t n = hex_len / 2;
    uint8_t* buf = (uint8_t*)malloc(n + 1);
    for (size_t i = 0; i < n; i++) {
        int hi = hex_nibble(hex[i * 2]);
        int lo = hex_nibble(hex[i * 2 + 1]);
        if (hi < 0 || lo < 0) { free(buf); return NULL; }
        buf[i] = (uint8_t)((hi << 4) | lo);
    }
    buf[n] = '\0';
    *out_len = n;
    return buf;
}

static void wbuf_hex(WBuf* b, const uint8_t* bytes, size_t n) {
    static const char HEX[] = "0123456789abcdef";
    wbuf_reserve(b, n * 2);
    for (size_t i = 0; i < n; i++) {
        char pair[2] = { HEX[(bytes[i] >> 4) & 0xF], HEX[bytes[i] & 0xF] };
        wbuf_append(b, pair, 2);
    }
}

static const char* skip_ws(const char* p) {
    while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    return p;
}

static char* json_parse_string(const char** pp, size_t* out_len) {
    const char* p = *pp;
    if (*p != '"') return NULL;
    p++;
    WBuf b = {0};
    wbuf_reserve(&b, 32);
    while (*p && *p != '"') {
        if (*p == '\\') {
            p++;
            if (!*p) { free(b.data); return NULL; }
            switch (*p) {
                case '"': wbuf_append(&b, "\"", 1); p++; break;
                case '\\': wbuf_append(&b, "\\", 1); p++; break;
                case '/': wbuf_append(&b, "/", 1); p++; break;
                case 'n': wbuf_append(&b, "\n", 1); p++; break;
                case 'r': wbuf_append(&b, "\r", 1); p++; break;
                case 't': wbuf_append(&b, "\t", 1); p++; break;
                case 'b': wbuf_append(&b, "\b", 1); p++; break;
                case 'f': wbuf_append(&b, "\f", 1); p++; break;
                case 'u': {
                    unsigned int cp = 0;
                    for (int k = 1; k <= 4; k++) {
                        int nib = hex_nibble(p[k]);
                        if (nib < 0) { free(b.data); return NULL; }
                        cp = (cp << 4) | (unsigned int)nib;
                    }
                    p += 5;
                    if (cp < 0x80) {
                        char ch = (char)cp;
                        wbuf_append(&b, &ch, 1);
                    } else if (cp < 0x800) {
                        char utf[2] = { (char)(0xC0 | (cp >> 6)), (char)(0x80 | (cp & 0x3F)) };
                        wbuf_append(&b, utf, 2);
                    } else {
                        char utf[3] = { (char)(0xE0 | (cp >> 12)), (char)(0x80 | ((cp >> 6) & 0x3F)), (char)(0x80 | (cp & 0x3F)) };
                        wbuf_append(&b, utf, 3);
                    }
                    break;
                }
                default: wbuf_append(&b, p, 1); p++; break;
            }
        } else {
            wbuf_append(&b, p, 1);
            p++;
        }
    }
    if (*p != '"') { free(b.data); return NULL; }
    *pp = p + 1;
    if (out_len) *out_len = b.len;
    return b.data ? b.data : strdup("");
}

static char* json_get_field_str(const char* json, const char* key, size_t* out_len) {
    const char* p = json;
    while (*p) {
        if (*p == '"') {
            const char* after = p;
            size_t klen = 0;
            char* k = json_parse_string(&after, &klen);
            if (!k) return NULL;
            const char* q = skip_ws(after);
            int is_key = (*q == ':');
            if (is_key && strcmp(k, key) == 0) {
                free(k);
                q = skip_ws(q + 1);
                if (*q != '"') return NULL;
                return json_parse_string(&q, out_len);
            }
            free(k);
            p = after;
        } else {
            p++;
        }
    }
    return NULL;
}

static int read_exact(FILE* f, uint8_t* dst, size_t n) {
    size_t got = 0;
    while (got < n) {
        size_t r = fread(dst + got, 1, n - got, f);
        if (r == 0) return 0;
        got += r;
    }
    return 1;
}

static void write_frame_json(const char* s, size_t len) {
    uint8_t hdr[4];
    uint32_t u = (uint32_t)len;
    hdr[0] = (uint8_t)((u >> 24) & 0xFF);
    hdr[1] = (uint8_t)((u >> 16) & 0xFF);
    hdr[2] = (uint8_t)((u >> 8) & 0xFF);
    hdr[3] = (uint8_t)(u & 0xFF);
    fwrite(hdr, 1, 4, stdout);
    if (len > 0) fwrite(s, 1, len, stdout);
    fflush(stdout);
}

static void reply_ok_str(const char* res, size_t res_len) {
    WBuf b = {0};
    wbuf_cstr(&b, "{\"ok\":true,\"result\":");
    wbuf_json_str(&b, res ? res : "", res_len);
    wbuf_cstr(&b, "}");
    write_frame_json(b.data, b.len);
    free(b.data);
}

static void reply_err(const char* msg, int trapped) {
    WBuf b = {0};
    wbuf_cstr(&b, trapped ? "{\"ok\":false,\"trapped\":true,\"error\":" : "{\"ok\":false,\"trapped\":false,\"error\":");
    wbuf_json_str(&b, msg ? msg : "unknown error", msg ? strlen(msg) : 13);
    wbuf_cstr(&b, "}");
    write_frame_json(b.data, b.len);
    free(b.data);
}

typedef struct { void* fn; const char* a; const char* ret; } CtxStr1;
static void tramp_str1(void* raw) {
    CtxStr1* ctx = (CtxStr1*)raw;
    typedef const char* (*Fn)(const char*);
    ctx->ret = ((Fn)ctx->fn)(ctx->a);
}

typedef struct { void* fn; const char* ret; } CtxStr0;
static void tramp_str0(void* raw) {
    CtxStr0* ctx = (CtxStr0*)raw;
    typedef const char* (*Fn)(void);
    ctx->ret = ((Fn)ctx->fn)();
}

typedef struct { void* fn; int64_t ret; } CtxI64_0;
static void tramp_i64_0(void* raw) {
    CtxI64_0* ctx = (CtxI64_0*)raw;
    typedef int64_t (*Fn)(void);
    ctx->ret = ((Fn)ctx->fn)();
}

typedef struct { void* fn; int64_t arg; int64_t ret; } CtxI64_1;
static void tramp_i64_1(void* raw) {
    CtxI64_1* ctx = (CtxI64_1*)raw;
    typedef int64_t (*Fn)(int64_t);
    ctx->ret = ((Fn)ctx->fn)(ctx->arg);
}

typedef struct { void* fn; const char* arg; int64_t ret; } CtxStrI64;
static void tramp_str_i64(void* raw) {
    CtxStrI64* ctx = (CtxStrI64*)raw;
    typedef int64_t (*Fn)(const char*);
    ctx->ret = ((Fn)ctx->fn)(ctx->arg);
}

typedef struct { void* fn; void* arg; void* ret; } CtxPtr1;
static void tramp_ptr1(void* raw) {
    CtxPtr1* ctx = (CtxPtr1*)raw;
    typedef void* (*Fn)(void*);
    ctx->ret = ((Fn)ctx->fn)(ctx->arg);
}
"#,
    );

    // Extern declarations for gateways
    for ep in &manifest.entrypoints {
        match ep.abi {
            HostAbi::JsonV1 => {
                writeln!(c, "extern const char* {}(const char*);", ep.symbol).unwrap()
            }
            HostAbi::CommandV1 => writeln!(c, "extern int64_t {}(void);", ep.symbol).unwrap(),
            HostAbi::ScalarI64V1 => writeln!(c, "extern int64_t {}(int64_t);", ep.symbol).unwrap(),
            HostAbi::BytesV1 | HostAbi::BatchF64V1 => {
                writeln!(c, "extern void* {}(void*);", ep.symbol).unwrap()
            }
        }
    }
    if let Some(state) = &manifest.state {
        writeln!(c, "extern const char* {}(void);", state.snapshot_symbol).unwrap();
        writeln!(c, "extern int64_t {}(const char*);", state.import_symbol).unwrap();
    }
    for (name, ty) in module.state_vars() {
        let cname = format!("__iris_state_{name}");
        match ty {
            IrType::Scalar(DType::I64) => writeln!(c, "extern int64_t {cname};").unwrap(),
            IrType::Scalar(DType::F64) => writeln!(c, "extern double {cname};").unwrap(),
            IrType::Scalar(DType::Bool) => writeln!(c, "extern uint8_t {cname};").unwrap(),
            IrType::Str => writeln!(c, "extern char* {cname};").unwrap(),
            IrType::List(_) => writeln!(c, "extern void* {cname};").unwrap(),
            _ => {}
        }
    }

    c.push_str(
        r#"
static void handle_call(const char* gateway, const char* payload, size_t payload_len) {
    char err_buf[512];
    err_buf[0] = '\0';
"#,
    );
    for ep in &manifest.entrypoints {
        writeln!(c, "    if (strcmp(gateway, \"{}\") == 0) {{", ep.gateway).unwrap();
        match ep.abi {
            HostAbi::JsonV1 => {
                writeln!(
                    c,
                    "        CtxStr1 ctx = {{ (void*)&{}, payload ? payload : \"\", NULL }};\n\
                     \x20       if (iris_call_trapped(tramp_str1, &ctx, err_buf, sizeof(err_buf)) != 0) {{ reply_err(err_buf, 1); return; }}\n\
                     \x20       const char* out = ctx.ret ? ctx.ret : \"\";\n\
                     \x20       reply_ok_str(out, strlen(out));\n\
                     \x20       return;",
                    ep.symbol
                )
                .unwrap();
            }
            HostAbi::CommandV1 => {
                writeln!(
                    c,
                    "        CtxI64_0 ctx = {{ (void*)&{}, 0 }};\n\
                     \x20       if (iris_call_trapped(tramp_i64_0, &ctx, err_buf, sizeof(err_buf)) != 0) {{ reply_err(err_buf, 1); return; }}\n\
                     \x20       char buf[64]; snprintf(buf, sizeof(buf), \"%lld\", (long long)ctx.ret);\n\
                     \x20       reply_ok_str(buf, strlen(buf));\n\
                     \x20       return;",
                    ep.symbol
                )
                .unwrap();
            }
            HostAbi::ScalarI64V1 => {
                writeln!(
                    c,
                    "        int64_t arg = payload ? strtoll(payload, NULL, 10) : 0;\n\
                     \x20       CtxI64_1 ctx = {{ (void*)&{}, arg, 0 }};\n\
                     \x20       if (iris_call_trapped(tramp_i64_1, &ctx, err_buf, sizeof(err_buf)) != 0) {{ reply_err(err_buf, 1); return; }}\n\
                     \x20       char buf[64]; snprintf(buf, sizeof(buf), \"%lld\", (long long)ctx.ret);\n\
                     \x20       reply_ok_str(buf, strlen(buf));\n\
                     \x20       return;",
                    ep.symbol
                )
                .unwrap();
            }
            HostAbi::BytesV1 => {
                writeln!(
                    c,
                    "        size_t nbytes = 0;\n\
                     \x20       uint8_t* raw = hex_decode_bytes(payload ? payload : \"\", payload ? payload_len : 0, &nbytes);\n\
                     \x20       if (!raw) {{ reply_err(\"invalid hex bytes payload\", 0); return; }}\n\
                     \x20       IrisList* in_list = iris_list_new();\n\
                     \x20       for (size_t i = 0; i < nbytes; i++) iris_list_push_i64(in_list, (int64_t)raw[i]);\n\
                     \x20       free(raw);\n\
                     \x20       iris_retain_kind(in_list, IRIS_RC_LIST);\n\
                     \x20       CtxPtr1 ctx = {{ (void*)&{}, in_list, NULL }};\n\
                     \x20       int trapped = iris_call_trapped(tramp_ptr1, &ctx, err_buf, sizeof(err_buf));\n\
                     \x20       iris_release_kind(in_list, IRIS_RC_LIST);\n\
                     \x20       if (trapped != 0) {{ reply_err(err_buf, 1); return; }}\n\
                     \x20       IrisList* out_list = (IrisList*)ctx.ret;\n\
                     \x20       int64_t olen = out_list ? iris_list_len(out_list) : 0;\n\
                     \x20       WBuf hex = {{0}};\n\
                     \x20       for (int64_t i = 0; i < olen; i++) {{\n\
                     \x20           int64_t v = iris_list_get_i64(out_list, i);\n\
                     \x20           if (v < 0 || v > 255) {{ free(hex.data); if (out_list) iris_release_kind(out_list, IRIS_RC_LIST); reply_err(\"bytes_v1 byte out of range\", 0); return; }}\n\
                     \x20           uint8_t b = (uint8_t)v;\n\
                     \x20           wbuf_hex(&hex, &b, 1);\n\
                     \x20       }}\n\
                     \x20       if (out_list) iris_release_kind(out_list, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(hex.data ? hex.data : \"\", hex.len);\n\
                     \x20       free(hex.data);\n\
                     \x20       return;",
                    ep.symbol
                )
                .unwrap();
            }
            HostAbi::BatchF64V1 => {
                writeln!(
                    c,
                    "        size_t nbytes = 0;\n\
                     \x20       uint8_t* raw = hex_decode_bytes(payload ? payload : \"\", payload ? payload_len : 0, &nbytes);\n\
                     \x20       if (!raw || (nbytes % 8) != 0) {{ free(raw); reply_err(\"invalid f64 batch payload\", 0); return; }}\n\
                     \x20       IrisList* in_list = iris_list_new();\n\
                     \x20       for (size_t i = 0; i + 8 <= nbytes; i += 8) {{\n\
                     \x20           double v = 0.0; memcpy(&v, raw + i, 8);\n\
                     \x20           iris_list_push_f64(in_list, v);\n\
                     \x20       }}\n\
                     \x20       free(raw);\n\
                     \x20       iris_retain_kind(in_list, IRIS_RC_LIST);\n\
                     \x20       CtxPtr1 ctx = {{ (void*)&{}, in_list, NULL }};\n\
                     \x20       int trapped = iris_call_trapped(tramp_ptr1, &ctx, err_buf, sizeof(err_buf));\n\
                     \x20       iris_release_kind(in_list, IRIS_RC_LIST);\n\
                     \x20       if (trapped != 0) {{ reply_err(err_buf, 1); return; }}\n\
                     \x20       IrisList* out_list = (IrisList*)ctx.ret;\n\
                     \x20       int64_t olen = out_list ? iris_list_len(out_list) : 0;\n\
                     \x20       WBuf hex = {{0}};\n\
                     \x20       for (int64_t i = 0; i < olen; i++) {{\n\
                     \x20           double v = iris_list_get_f64(out_list, i);\n\
                     \x20           uint8_t le[8]; memcpy(le, &v, 8);\n\
                     \x20           wbuf_hex(&hex, le, 8);\n\
                     \x20       }}\n\
                     \x20       if (out_list) iris_release_kind(out_list, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(hex.data ? hex.data : \"\", hex.len);\n\
                     \x20       free(hex.data);\n\
                     \x20       return;",
                    ep.symbol
                )
                .unwrap();
            }
        }
        c.push_str("    }\n");
    }
    c.push_str("    reply_err(\"unknown gateway\", 0);\n}\n\n");

    // Contract snapshot / import
    c.push_str("static void handle_snapshot_contract(void) {\n");
    if let Some(state) = &manifest.state {
        writeln!(
            c,
            "    char err_buf[512]; err_buf[0] = '\\0';\n\
             \x20   CtxStr0 ctx = {{ (void*)&{}, NULL }};\n\
             \x20   if (iris_call_trapped(tramp_str0, &ctx, err_buf, sizeof(err_buf)) != 0) {{ reply_err(err_buf, 1); return; }}\n\
             \x20   const char* out = ctx.ret ? ctx.ret : \"\";\n\
             \x20   reply_ok_str(out, strlen(out));",
            state.snapshot_symbol
        )
        .unwrap();
    } else {
        c.push_str("    reply_err(\"no state contract\", 0);\n");
    }
    c.push_str("}\n\nstatic void handle_import_contract(const char* payload) {\n");
    if let Some(state) = &manifest.state {
        writeln!(
            c,
            "    char err_buf[512]; err_buf[0] = '\\0';\n\
             \x20   CtxStrI64 ctx = {{ (void*)&{}, payload ? payload : \"\", -1 }};\n\
             \x20   if (iris_call_trapped(tramp_str_i64, &ctx, err_buf, sizeof(err_buf)) != 0) {{ reply_err(err_buf, 1); return; }}\n\
             \x20   if (ctx.ret != 0) {{ reply_err(\"state import rejected\", 0); return; }}\n\
             \x20   reply_ok_str(\"0\", 1);",
            state.import_symbol
        )
        .unwrap();
    } else {
        c.push_str("    (void)payload;\n    reply_err(\"no state contract\", 0);\n");
    }
    c.push_str("}\n\n");

    // get_var / set_var for top-level state_vars
    c.push_str("static void handle_get_var(const char* name) {\n");
    for (name, ty) in module.state_vars() {
        let cname = format!("__iris_state_{name}");
        writeln!(c, "    if (strcmp(name, \"{name}\") == 0) {{").unwrap();
        match ty {
            IrType::Scalar(DType::I64) => writeln!(
                c,
                "        char buf[64]; snprintf(buf, sizeof(buf), \"%lld\", (long long){cname}); reply_ok_str(buf, strlen(buf)); return;"
            )
            .unwrap(),
            IrType::Scalar(DType::F64) => writeln!(
                c,
                "        uint8_t le[8]; memcpy(le, &{cname}, 8); WBuf hex = {{0}}; wbuf_hex(&hex, le, 8); reply_ok_str(hex.data ? hex.data : \"\", hex.len); free(hex.data); return;"
            )
            .unwrap(),
            IrType::Scalar(DType::Bool) => writeln!(
                c,
                "        reply_ok_str(({cname} & 1) ? \"1\" : \"0\", 1); return;"
            )
            .unwrap(),
            IrType::Str => writeln!(
                c,
                "        const char* s = {cname} ? {cname} : \"\"; WBuf hex = {{0}}; wbuf_hex(&hex, (const uint8_t*)s, strlen(s)); reply_ok_str(hex.data ? hex.data : \"\", hex.len); free(hex.data); return;"
            )
            .unwrap(),
            IrType::List(elem) => match elem.as_ref() {
                IrType::Scalar(DType::I64) => writeln!(
                    c,
                    "        IrisList* lst = (IrisList*){cname}; int64_t n = lst ? iris_list_len(lst) : 0; WBuf b = {{0}};\n\
                     \x20       for (int64_t i = 0; i < n; i++) {{ if (i) wbuf_cstr(&b, \",\"); char tmp[64]; snprintf(tmp, sizeof(tmp), \"%lld\", (long long)iris_list_get_i64(lst, i)); wbuf_cstr(&b, tmp); }}\n\
                     \x20       reply_ok_str(b.data ? b.data : \"\", b.len); free(b.data); return;"
                )
                .unwrap(),
                IrType::Scalar(DType::F64) => writeln!(
                    c,
                    "        IrisList* lst = (IrisList*){cname}; int64_t n = lst ? iris_list_len(lst) : 0; WBuf hex = {{0}};\n\
                     \x20       for (int64_t i = 0; i < n; i++) {{ double v = iris_list_get_f64(lst, i); uint8_t le[8]; memcpy(le, &v, 8); wbuf_hex(&hex, le, 8); }}\n\
                     \x20       reply_ok_str(hex.data ? hex.data : \"\", hex.len); free(hex.data); return;"
                )
                .unwrap(),
                IrType::Scalar(DType::Bool) => writeln!(
                    c,
                    "        IrisList* lst = (IrisList*){cname}; int64_t n = lst ? iris_list_len(lst) : 0; WBuf b = {{0}};\n\
                     \x20       for (int64_t i = 0; i < n; i++) {{ wbuf_cstr(&b, iris_list_get_i64(lst, i) ? \"1\" : \"0\"); }}\n\
                     \x20       reply_ok_str(b.data ? b.data : \"\", b.len); free(b.data); return;"
                )
                .unwrap(),
                IrType::Str => writeln!(
                    c,
                    "        IrisList* lst = (IrisList*){cname}; int64_t n = lst ? iris_list_len(lst) : 0; WBuf b = {{0}};\n\
                     \x20       for (int64_t i = 0; i < n; i++) {{ if (i) wbuf_cstr(&b, \",\"); IrisVal* box = iris_list_get(lst, i); char* s = iris_unbox_str(box); if (!s) s = \"\"; wbuf_hex(&b, (const uint8_t*)s, strlen(s)); }}\n\
                     \x20       reply_ok_str(b.data ? b.data : \"\", b.len); free(b.data); return;"
                )
                .unwrap(),
                _ => writeln!(c, "        reply_err(\"unsupported state list element\", 0); return;").unwrap(),
            },
            _ => writeln!(c, "        reply_err(\"unsupported state var type\", 0); return;").unwrap(),
        }
        c.push_str("    }\n");
    }
    c.push_str("    reply_err(\"unknown state var\", 0);\n}\n\nstatic void handle_set_var(const char* name, const char* payload, size_t payload_len) {\n");
    for (name, ty) in module.state_vars() {
        let cname = format!("__iris_state_{name}");
        writeln!(c, "    if (strcmp(name, \"{name}\") == 0) {{").unwrap();
        match ty {
            IrType::Scalar(DType::I64) => writeln!(
                c,
                "        {cname} = payload ? strtoll(payload, NULL, 10) : 0; reply_ok_str(\"1\", 1); return;"
            )
            .unwrap(),
            IrType::Scalar(DType::F64) => writeln!(
                c,
                "        size_t nb = 0; uint8_t* raw = hex_decode_bytes(payload ? payload : \"\", payload ? payload_len : 0, &nb);\n\
                 \x20       if (!raw || nb != 8) {{ free(raw); reply_err(\"invalid f64 state\", 0); return; }}\n\
                 \x20       memcpy(&{cname}, raw, 8); free(raw); reply_ok_str(\"1\", 1); return;"
            )
            .unwrap(),
            IrType::Scalar(DType::Bool) => writeln!(
                c,
                "        {cname} = (payload && payload[0] == '1') ? 1 : 0; reply_ok_str(\"1\", 1); return;"
            )
            .unwrap(),
            IrType::Str => writeln!(
                c,
                "        size_t nb = 0; uint8_t* raw = hex_decode_bytes(payload ? payload : \"\", payload ? payload_len : 0, &nb);\n\
                 \x20       if (!raw) {{ reply_err(\"invalid str state\", 0); return; }}\n\
                 \x20       IrisVal* boxed = iris_box_str((const char*)raw); free(raw);\n\
                 \x20       char* copy = iris_unbox_str(boxed);\n\
                 \x20       iris_retain_kind(copy, IRIS_RC_STR); iris_drop_box(boxed);\n\
                 \x20       char* old = {cname}; {cname} = copy; if (old) iris_release_kind(old, IRIS_RC_STR);\n\
                 \x20       reply_ok_str(\"1\", 1); return;"
            )
            .unwrap(),
            IrType::List(elem) => match elem.as_ref() {
                IrType::Scalar(DType::I64) => writeln!(
                    c,
                    "        IrisList* lst = iris_list_new();\n\
                     \x20       if (payload && payload[0]) {{\n\
                     \x20           const char* p = payload;\n\
                     \x20           while (*p) {{ char* end = NULL; int64_t v = strtoll(p, &end, 10); iris_list_push_i64(lst, v); if (!end || *end != ',') break; p = end + 1; }}\n\
                     \x20       }}\n\
                     \x20       iris_retain_kind(lst, IRIS_RC_LIST); void* old = {cname}; {cname} = lst; if (old) iris_release_kind(old, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(\"1\", 1); return;"
                )
                .unwrap(),
                IrType::Scalar(DType::F64) => writeln!(
                    c,
                    "        size_t nb = 0; uint8_t* raw = hex_decode_bytes(payload ? payload : \"\", payload ? payload_len : 0, &nb);\n\
                     \x20       if (!raw || (nb % 8) != 0) {{ free(raw); reply_err(\"invalid list<f64>\", 0); return; }}\n\
                     \x20       IrisList* lst = iris_list_new();\n\
                     \x20       for (size_t i = 0; i + 8 <= nb; i += 8) {{ double v = 0; memcpy(&v, raw + i, 8); iris_list_push_f64(lst, v); }}\n\
                     \x20       free(raw); iris_retain_kind(lst, IRIS_RC_LIST); void* old = {cname}; {cname} = lst; if (old) iris_release_kind(old, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(\"1\", 1); return;"
                )
                .unwrap(),
                IrType::Scalar(DType::Bool) => writeln!(
                    c,
                    "        IrisList* lst = iris_list_new();\n\
                     \x20       if (payload) {{ for (size_t i = 0; i < payload_len; i++) iris_list_push_i64(lst, payload[i] == '1' ? 1 : 0); }}\n\
                     \x20       iris_retain_kind(lst, IRIS_RC_LIST); void* old = {cname}; {cname} = lst; if (old) iris_release_kind(old, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(\"1\", 1); return;"
                )
                .unwrap(),
                IrType::Str => writeln!(
                    c,
                    "        IrisList* lst = iris_list_new();\n\
                     \x20       if (payload && payload_len > 0) {{\n\
                     \x20           const char* seg = payload;\n\
                     \x20           while (1) {{\n\
                     \x20               const char* comma = strchr(seg, ',');\n\
                     \x20               size_t slen = comma ? (size_t)(comma - seg) : strlen(seg);\n\
                     \x20               size_t nb = 0; uint8_t* raw = hex_decode_bytes(seg, slen, &nb);\n\
                     \x20               if (!raw) {{ iris_release_kind(lst, IRIS_RC_LIST); reply_err(\"invalid list<str>\", 0); return; }}\n\
                     \x20               IrisVal* box = iris_box_str((const char*)raw); free(raw);\n\
                     \x20               iris_list_push(lst, box); iris_drop_box(box);\n\
                     \x20               if (!comma) break; seg = comma + 1;\n\
                     \x20           }}\n\
                     \x20       }}\n\
                     \x20       iris_retain_kind(lst, IRIS_RC_LIST); void* old = {cname}; {cname} = lst; if (old) iris_release_kind(old, IRIS_RC_LIST);\n\
                     \x20       reply_ok_str(\"1\", 1); return;"
                )
                .unwrap(),
                _ => writeln!(c, "        reply_err(\"unsupported state list element\", 0); return;").unwrap(),
            },
            _ => writeln!(c, "        reply_err(\"unsupported state var type\", 0); return;").unwrap(),
        }
        c.push_str("    }\n");
    }
    c.push_str(
        r#"    (void)payload; (void)payload_len;
    reply_err("unknown state var", 0);
}

int iris_worker_loop(void) {
#ifdef _WIN32
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
#endif
    for (;;) {
        uint8_t hdr[4];
        if (!read_exact(stdin, hdr, 4)) break;
        uint32_t len = ((uint32_t)hdr[0] << 24) | ((uint32_t)hdr[1] << 16) | ((uint32_t)hdr[2] << 8) | (uint32_t)hdr[3];
        if (len == 0 || len > LIVE_MAX_FRAME) {
            reply_err("invalid request frame length", 0);
            break;
        }
        char* req = (char*)malloc((size_t)len + 1);
        if (!req || !read_exact(stdin, (uint8_t*)req, (size_t)len)) {
            free(req);
            break;
        }
        req[len] = '\0';

        char* op = json_get_field_str(req, "op", NULL);
        if (!op) {
            free(req);
            reply_err("missing op", 0);
            continue;
        }
        if (strcmp(op, "shutdown") == 0) {
            free(op);
            free(req);
            reply_ok_str("bye", 3);
            break;
        }
        if (strcmp(op, "snapshot_state") == 0) {
            free(op);
            free(req);
            handle_snapshot_contract();
            continue;
        }
        if (strcmp(op, "import_state") == 0) {
            char* payload = json_get_field_str(req, "payload", NULL);
            free(op);
            free(req);
            handle_import_contract(payload);
            free(payload);
            continue;
        }
        if (strcmp(op, "get_var") == 0) {
            char* name = json_get_field_str(req, "gateway", NULL);
            free(op);
            free(req);
            handle_get_var(name ? name : "");
            free(name);
            continue;
        }
        if (strcmp(op, "set_var") == 0) {
            size_t plen = 0;
            char* name = json_get_field_str(req, "gateway", NULL);
            char* payload = json_get_field_str(req, "payload", &plen);
            free(op);
            free(req);
            handle_set_var(name ? name : "", payload, plen);
            free(name);
            free(payload);
            continue;
        }
        if (strcmp(op, "call") == 0) {
            size_t plen = 0;
            char* gateway = json_get_field_str(req, "gateway", NULL);
            char* payload = json_get_field_str(req, "payload", &plen);
            free(op);
            free(req);
            handle_call(gateway ? gateway : "", payload, plen);
            free(gateway);
            free(payload);
            continue;
        }
        free(op);
        free(req);
        reply_err("unknown op", 0);
    }
    return 0;
}
"#,
    );

    Ok(c)
}

/// Like `build_binary` but uses the eval wrapper: the entry function's return
/// value is printed to stdout instead of being used as the process exit code.
/// Used by `EmitKind::Eval` so that tests get the same output as the interpreter.
pub fn build_binary_for_eval(
    module: &IrModule,
    output_path: &Path,
) -> Result<PathBuf, CodegenError> {
    build_binary_for_eval_with_target(module, output_path, None)
}

/// Like `build_binary_for_eval` but overrides the LLVM/clang target triple.
pub fn build_binary_for_eval_with_target(
    module: &IrModule,
    output_path: &Path,
    target: Option<&str>,
) -> Result<PathBuf, CodegenError> {
    use crate::codegen::llvm_ir::emit_llvm_ir_for_eval;
    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    if target.is_some() {
        build_binary_impl(
            crate::codegen::llvm_ir::emit_llvm_ir_for_eval_with_target(module, target)?,
            output_path,
            target,
            link_libs,
        )
    } else {
        let opts = NativeBuildOptions {
            code: ProgramCode::InParts,
            ..Default::default()
        };
        let llvm_ir = emit_llvm_ir_for_eval(module)?;
        build_binary_impl_with_options(llvm_ir, output_path, None, link_libs, false, false, &opts)
    }
}

/// Build and execute a temporary native binary using the eval wrapper.
///
/// The entry function's return value is printed to stdout, matching the
/// observable behavior of `EmitKind::Eval`.
pub fn execute_binary_for_eval(module: &IrModule) -> Result<String, CodegenError> {
    execute_binary_for_eval_with_target(module, None)
}

/// Like `execute_binary_for_eval` but overrides the LLVM/clang target triple.
pub fn execute_binary_for_eval_with_target(
    module: &IrModule,
    target: Option<&str>,
) -> Result<String, CodegenError> {
    let output = run_binary_for_eval_entry_capture(module, None, target)?;
    eval_output(module, output)
}

/// A program built for evaluation, to run any number of times. The file goes
/// when this does.
pub(crate) struct EvalProgram(TempExeGuard);

impl EvalProgram {
    pub(crate) fn build(module: &IrModule) -> Result<Self, CodegenError> {
        let binary = build_binary_for_eval_with_target(module, &temp_eval_binary_path(), None)?;
        Ok(EvalProgram(TempExeGuard(runnable_path(&binary))))
    }

    /// Runs it, and gives the time from its start to its end.
    pub(crate) fn run(&self, module: &IrModule) -> Result<std::time::Duration, CodegenError> {
        let started = std::time::Instant::now();
        let output = run_eval_binary(&self.0 .0)?;
        let time = started.elapsed();
        eval_output(module, output).map(|_| time)
    }
}

/// What the program printed, or the error it ended with.
fn eval_output(module: &IrModule, output: std::process::Output) -> Result<String, CodegenError> {
    // Undo the Windows CRT's text-mode translation so eval output matches the
    // interpreter: a program's `\n` reaches us as `\r\n`, and genuine `\r\n`
    // data reaches us as `\r\r\n`, which this collapses back correctly.
    //
    // Do NOT additionally map lone `\r` to `\n`. That destroyed real carriage
    // returns in program data — `http_get_request` emits a correct
    // `GET / HTTP/1.1\r\nHost: …` and eval reported `\n\n`, which looked like a
    // codegen bug for as long as it went unmeasured. The compiled binary was
    // right all along; only this capture was wrong.
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    if output.status.code() == Some(101) {
        let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
        if let Some((before, report)) = split_runtime_report(&stderr) {
            return Err(report.into_error(module.source.as_deref(), stdout, before.to_string()));
        }
    }
    if output.status.success() {
        // What the program wrote to stderr, as the interpreter would have.
        use std::io::Write;
        let mut err = std::io::stderr();
        let _ = err.write_all(&output.stderr);
        let _ = err.flush();
    }
    if !output.status.success() {
        let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
        // A runtime panic already says what failed; the exit code adds nothing.
        let detail = match stderr.trim() {
            "" => describe_exit(&output.status),
            text if output.status.code() == Some(101) => {
                text.trim_start_matches("panic: ").to_string()
            }
            text => format!("{text} ({})", describe_exit(&output.status)),
        };
        // 101 is a runtime error's, and a crash has a code beyond a byte.
        let code = output
            .status
            .code()
            .filter(|c| (1..=255).contains(c) && *c != 101);
        let wrote = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
        return Err(CodegenError::NativeRun {
            detail,
            stdout,
            chosen: code.map(|code| (code, wrote)),
        });
    }
    Ok(stdout)
}

/// A runtime error as the native runtime reports it (`iris_format_report`
/// in iris_runtime.c):
///
/// ```text
/// error[E0403]: index 5 is out of bounds for length 3
///  --> main.iris:4:5
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeReport {
    pub code: &'static str,
    pub message: String,
    /// File as messages show it, and 1-based line and column, when the
    /// runtime knew them.
    pub position: Option<(String, u32, u32)>,
}

impl RuntimeReport {
    /// As an error that renders with the source line, given the main
    /// file's lines.
    pub fn into_error(
        self,
        source: Option<&crate::ir::module::SourceLines>,
        stdout: String,
        stderr: String,
    ) -> CodegenError {
        let span = self
            .position
            .and_then(|(file, line, col)| source?.offset(&file, line, col))
            .map(|byte| (byte, byte + 1));
        CodegenError::Runtime {
            code: self.code,
            message: self.message,
            span,
            stdout,
            stderr,
        }
    }
}

/// The report at the end of a failed program's output, and the output
/// before it (what the program itself printed).
pub fn split_runtime_report(text: &str) -> Option<(&str, RuntimeReport)> {
    let start = text
        .match_indices("error[E04")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || text[..i].ends_with('\n'))
        .last()?;
    let (code, rest) = text[start..].strip_prefix("error[")?.split_once("]: ")?;
    let parse_location = |loc: &str| -> Option<(String, u32, u32)> {
        let mut parts = loc.trim_end().rsplitn(3, ':');
        let col = parts.next()?.parse().ok()?;
        let line = parts.next()?.parse().ok()?;
        Some((parts.next()?.to_string(), line, col))
    };
    // The message ends where the position starts: it can have several lines.
    let located = rest.match_indices('\n').find_map(|(end, _)| {
        let line = rest[end + 1..].lines().next()?;
        let position = parse_location(line.trim_start().strip_prefix("--> ")?)?;
        Some((&rest[..end], position))
    });
    let (message, position) = match located {
        Some((message, position)) => (message, Some(position)),
        // An assert's message carries its own position (`... at file:4:5`).
        None => {
            let own = rest.trim_end().rsplit_once(" at ");
            (rest, own.and_then(|(_, loc)| parse_location(loc)))
        }
    };
    let report = RuntimeReport {
        code: crate::error::runtime_code(code),
        message: message.trim_end().to_string(),
        position,
    };
    Some((&text[..start], report))
}

pub(crate) fn run_binary_for_eval_entry_capture(
    module: &IrModule,
    entry_name: Option<&str>,
    target: Option<&str>,
) -> Result<std::process::Output, CodegenError> {
    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    let bin_path = if let Some(name) = entry_name {
        build_binary_impl(
            crate::codegen::llvm_ir::emit_llvm_ir_for_named_eval_with_target(
                module,
                Some(name),
                target,
            )?,
            &temp_eval_binary_path(),
            target,
            link_libs,
        )?
    } else {
        build_binary_for_eval_with_target(module, &temp_eval_binary_path(), target)?
    };
    // Removed on every exit path, including a timeout.
    let program = TempExeGuard(runnable_path(&bin_path));
    run_eval_binary(&program.0)
}

/// Runs a program built for evaluation.
fn run_eval_binary(run_path: &Path) -> Result<std::process::Output, CodegenError> {
    // Run the native binary with a timeout. Programs that use spawn/TCP may hang
    // indefinitely in the native runtime, so we fall back to the interpreter.
    //
    // The limit is configurable because it is wall-clock, not work: on a slow or
    // loaded machine a correct program can exceed a fixed budget and be reported
    // as a failure, which is a false negative rather than a real defect.
    let timeout_secs = native_timeout_secs();
    let output = run_with_timeout(run_path, std::time::Duration::from_secs(timeout_secs), None)
        .map_err(|failure| CodegenError::NativeRun {
            detail: match failure {
                RunFailure::TooLong => format!(
                    "no result after {timeout_secs}s; raise IRIS_NATIVE_TIMEOUT if it needs longer"
                ),
                RunFailure::System(e) => format!("the program could not be started: {e}"),
            },
            stdout: String::new(),
            chosen: None,
        })?;
    Ok(output)
}

/// Write `contents` to `path` unless the build does not need it.
fn write_source(enabled: bool, path: &Path, contents: &str) -> std::io::Result<()> {
    if enabled {
        std::fs::write(path, contents)
    } else {
        Ok(())
    }
}

/// The cache directory holding `pre`'s objects, written there once. The name
/// carries the target and the hash of the runtime sources the objects were
/// built from, so a different compiler version never reuses them. `None` when
/// no cache directory can be written; the caller stages the objects itself.
fn prebuilt_object_dir(pre: &'static PrebuiltRuntime) -> Option<PathBuf> {
    let triple: String = pre
        .triple
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = runtime_cache_dir().join(format!("prebuilt-{triple}-{RUNTIME_SOURCES_HASH}"));
    std::fs::create_dir_all(&dir).ok()?;
    for (name, bytes) in pre.objects {
        let path = dir.join(name);
        // Of the right size is not enough: one written just before the
        // computer went down holds zeros.
        let current = || std::fs::read(&path).is_ok_and(|there| there == *bytes);
        if current() {
            continue;
        }
        // Written beside, then renamed, so a concurrent build never links a
        // half-written object.
        // Unique per thread as well as per process: two threads of one
        // process wrote the same pending file.
        let pending = dir.join(
            format!(
                "{name}.{}.{:?}.tmp",
                std::process::id(),
                std::thread::current().id()
            )
            .replace(['(', ')'], ""),
        );
        std::fs::write(&pending, bytes).ok()?;
        if std::fs::rename(&pending, &path).is_err() {
            let _ = std::fs::remove_file(&pending);
            if !current() {
                return None;
            }
        }
    }
    Some(dir)
}

/// Deduplicated candidate IRIS installation roots in lookup priority order.
///
/// Supports both flat layouts (`<prefix>/iris.exe`, portable zip, Inno Setup)
/// and FHS/prefix layouts (`<prefix>/bin/iris`, `~/.iris/bin/iris`, Homebrew, Linux packages).
pub(crate) fn install_prefix_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };

    if let Some(home) = std::env::var_os("IRIS_HOME").filter(|v| !v.is_empty()) {
        push_unique(PathBuf::from(home));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push_unique(dir.to_path_buf());
            if let Some(parent) = dir.parent() {
                push_unique(parent.to_path_buf());
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(lad) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(lad).join("Programs").join("IRIS"));
        }
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(home).join(".iris"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            push_unique(PathBuf::from(home).join(".iris"));
        }
        #[cfg(target_os = "macos")]
        push_unique(PathBuf::from("/usr/local/share/iris"));
        #[cfg(target_os = "linux")]
        push_unique(PathBuf::from("/usr/share/iris"));
    }

    dirs
}

/// What `iris doctor` reports about the native toolchain.
pub struct ToolchainReport {
    /// A prebuilt runtime exists for the host target, so ordinary builds
    /// need no C compiler.
    pub prebuilt_runtime: bool,
    /// The clang IRIS would run (a bare `clang` when none was found).
    pub clang: String,
    pub lld: Option<String>,
    pub sysroot_include: Option<String>,
    pub sysroot_lib: Option<String>,
    pub sysroot_gcc: Option<String>,
    pub ui_host: Option<PathBuf>,
}

pub fn toolchain_report() -> ToolchainReport {
    ToolchainReport {
        prebuilt_runtime: find_prebuilt_runtime(crate::codegen::native_target_triple()).is_some(),
        clang: find_clang(),
        lld: find_lld(),
        sysroot_include: msys2_ucrt64_include(),
        sysroot_lib: msys2_ucrt64_lib(),
        sysroot_gcc: msys2_gcc_lib(),
        ui_host: crate::codegen::helpers::UI.installed(),
    }
}

/// The version in the first line of `clang --version`. None for Apple's clang,
/// which counts its versions differently.
pub(crate) fn clang_version(first_line: &str) -> Option<(u32, u32, u32)> {
    if first_line.contains("Apple") {
        return None;
    }
    let number = first_line.split("version ").nth(1)?;
    let mut parts = number
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// What to say about an LLVM older than the one IRIS is made for: with LLVM 20
/// some programs crashed. None for one that is new enough.
pub(crate) fn old_llvm(version: (u32, u32, u32)) -> Option<String> {
    let wanted = crate::codegen::llvm_c_api::RECOMMENDED_LLVM_VERSION;
    let major: u32 = wanted.split('.').next()?.parse().ok()?;
    let (found, minor, patch) = version;
    (found < major).then(|| {
        format!(
            "LLVM {found}.{minor}.{patch} is older than {wanted}, which IRIS is made for: \
             programs built with it can crash. `iris setup` installs the right one"
        )
    })
}

/// Warns once about an old LLVM; `IRIS_ALLOW_OLD_LLVM=1` accepts it.
fn warn_about_old_llvm(version: Option<(u32, u32, u32)>) {
    static SAID: std::sync::Once = std::sync::Once::new();
    let Some(text) = version.and_then(old_llvm) else {
        return;
    };
    if std::env::var_os("IRIS_ALLOW_OLD_LLVM").is_none_or(|v| v.is_empty() || v == "0") {
        SAID.call_once(|| eprintln!("warning: {text}"));
    }
}

fn version_of_clang(clang: &str) -> Option<(u32, u32, u32)> {
    let mut cmd = Command::new(clang);
    configure_bundled_llvm_env(&mut cmd, clang);
    let out = cmd.arg("--version").output().ok()?;
    clang_version(String::from_utf8_lossy(&out.stdout).lines().next()?)
}

/// `IRIS_VERBOSE=1`: report how a native build was done (prebuilt runtime,
/// which linker). Off by default, so `iris run` prints only the program.
pub fn verbose() -> bool {
    std::env::var_os("IRIS_VERBOSE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// With `IRIS_VERBOSE=1`, prints how long a step of the build took.
pub(crate) fn report_step(step: &str, started: std::time::Instant) {
    if verbose() {
        eprintln!("iris: {step} in {} ms", started.elapsed().as_millis());
    }
}

/// `text` without ANSI colour sequences, for embedding in a diagnostic.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// An exit status in words: the code, and on Windows what a crash code means.
pub fn describe_exit(status: &std::process::ExitStatus) -> String {
    match status.code() {
        Some(code) => {
            let unsigned = code as u32;
            let meaning = match unsigned {
                0xC0000005 => " -- access violation",
                0xC0000374 => " -- heap corruption",
                0xC0000409 => " -- aborted (failed assert, panic or fast-fail)",
                0xC00000FD => " -- stack overflow",
                0xC0000135 => " -- a DLL it needs was not found",
                _ => "",
            };
            if unsigned >= 0xC0000000 {
                format!("exit 0x{unsigned:X}{meaning}")
            } else {
                format!("exit {code}")
            }
        }
        None => "terminated by a signal".into(),
    }
}

/// Wall-clock budget for a natively built program run under `--emit eval`.
///
/// Override with `IRIS_NATIVE_TIMEOUT` (seconds). Values that do not parse, or a
/// zero, fall back to the default rather than disabling the timeout — an
/// unbounded wait would hang the whole test suite on a single spawning program.
pub(crate) fn native_timeout_secs() -> u64 {
    const DEFAULT_NATIVE_TIMEOUT_SECS: u64 = 15;
    std::env::var("IRIS_NATIVE_TIMEOUT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_NATIVE_TIMEOUT_SECS)
}

/// Whether to skip native compilation entirely and interpret instead.
///
/// Set `IRIS_FORCE_INTERP=1` to enable. `--emit eval` otherwise compiles and
/// links a native binary per program, which dominates test-suite runtime: the
/// suite pays a clang invocation per test even though the interpreter would
/// answer in milliseconds. This is the switch that makes the suite fast enough
/// to iterate on, and it also removes native-timeout flakiness from CI.
pub fn force_interpreter() -> bool {
    matches!(
        std::env::var("IRIS_FORCE_INTERP").ok().as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Why a built program gave no result.
enum RunFailure {
    TooLong,
    /// The system did not start it, or lost track of it.
    System(std::io::Error),
}

/// Tells a program that this compiler starts where the libraries that come
/// with the compiler are: `iris_net_tls`, `iris_evolve_host`, `iris_ui_host`.
pub fn share_helper_folder(program: &mut std::process::Command) {
    let compiler = std::env::current_exe().ok();
    let folder = compiler.as_deref().and_then(Path::parent);
    if let (None, Some(folder)) = (std::env::var_os("IRIS_HOST_DIR"), folder) {
        program.env("IRIS_HOST_DIR", folder);
    }
}

/// Run a child process and wait for it to finish, with a timeout.
fn run_with_timeout(
    bin: &std::path::Path,
    timeout: std::time::Duration,
    test_index: Option<usize>,
) -> Result<std::process::Output, RunFailure> {
    let program_args = crate::program_args().unwrap_or_default();
    let mut cmd = std::process::Command::new(bin);
    cmd.args(program_args.iter().skip(1))
        // The report goes to stderr, where this reads it back.
        .env_remove("IRIS_ERROR_FILE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(index) = test_index {
        cmd.arg(index.to_string());
    }
    share_helper_folder(&mut cmd);
    let policy = crate::security::get_security_policy();
    if !policy.is_default_permissive() {
        cmd.env("IRIS_SANDBOX", "1")
            .env("IRIS_SECURITY_POLICY", policy.to_runtime_spec());
    }
    let mut child = cmd.spawn().map_err(RunFailure::System)?;
    // Drain both pipes while waiting: a program that prints more than a pipe
    // holds would otherwise block on write until the timeout, and `--emit eval`
    // would then fall back to the interpreter.
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout.join().unwrap_or_default(),
                    stderr: stderr.join().unwrap_or_default(),
                });
            }
            Ok(None) => {
                let waited = started.elapsed();
                if waited >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RunFailure::TooLong);
                }
                // Look again after a twentieth of the time so far: soon for a
                // short program, seldom for a long one.
                std::thread::sleep((waited / 20).clamp(
                    std::time::Duration::from_millis(1),
                    std::time::Duration::from_millis(50),
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunFailure::System(e));
            }
        }
    }
}

/// Keep the binary alive until every selected test has finished.
pub(crate) struct NativeTests(TempExeGuard);

impl NativeTests {
    pub(crate) fn build(module: &IrModule, names: &[String]) -> Result<Self, CodegenError> {
        let link_libs = module
            .extern_fns
            .iter()
            .filter_map(|e| e.link_lib.clone())
            .collect();
        let bin = build_binary_impl(
            crate::codegen::llvm_ir::emit_llvm_ir_for_tests(module, names, None)?,
            &temp_eval_binary_path(),
            None,
            link_libs,
        )?;
        Ok(Self(TempExeGuard(runnable_path(&bin))))
    }

    pub(crate) fn run(&self, index: usize) -> Result<std::process::Output, CodegenError> {
        let TempExeGuard(run_path) = &self.0;
        let timeout_secs = native_timeout_secs();
        let timeout = std::time::Duration::from_secs(timeout_secs);
        run_with_timeout(run_path, timeout, Some(index)).map_err(|failure| {
            let detail = match failure {
                RunFailure::TooLong => format!(
                    "native test timed out after {timeout_secs}s; \
                     raise IRIS_NATIVE_TIMEOUT to allow a longer test"
                ),
                RunFailure::System(e) => format!("the test could not be started: {e}"),
            };
            CodegenError::Unsupported {
                backend: "native-test".into(),
                detail,
            }
        })
    }
}

/// The absolute path to start a built program from. `canonicalize` gives a
/// Windows verbatim path (`\\?\C:\...`), which the program then sees as
/// `args()[0]`: a folder made from it (`//?/C:/...` once its separators are
/// turned around) is a device-namespace path the runtime sandbox refuses, so
/// a program reading a file beside its own executable failed natively only
/// (known-issues #171). The prefix is dropped where the path has an ordinary
/// form (`C:\...`, or `\\server\share\...` for `\\?\UNC\...`).
///
/// The program is about to be started for a source file: it is told which
/// (`IRIS_PROGRAM_PATH`), so its `args()[0]` is that file and not the
/// temporary executable, the same as interpreted (#171).
pub fn runnable_path(path: &Path) -> PathBuf {
    if let Some(program) = crate::program_args().and_then(|a| a.into_iter().next()) {
        std::env::set_var("IRIS_PROGRAM_PATH", program);
    }
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim_prefix(full)
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return PathBuf::from(rest);
        }
    }
    path
}

fn temp_eval_binary_path() -> PathBuf {
    let pid = std::process::id();
    let tid = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    std::env::temp_dir().join(format!(
        "iris_eval_{}_{}_{}{}",
        pid,
        tid,
        nanos,
        std::env::consts::EXE_SUFFIX
    ))
}

fn _build_binary_from_llvm_ir(
    llvm_ir: String,
    output_path: &Path,
    target: Option<&str>,
) -> Result<PathBuf, CodegenError> {
    build_binary_impl(llvm_ir, output_path, target, vec![])
}

fn build_binary_impl(
    llvm_ir: String,
    output_path: &Path,
    target: Option<&str>,
    link_libs: Vec<String>,
) -> Result<PathBuf, CodegenError> {
    build_binary_impl_with(llvm_ir, output_path, target, link_libs, false, false)
}

/// Build a native executable carrying DWARF debug information, compiled at
/// `-O0` so stepping follows the source. `module` and `source_map` come from
/// `compile_file_to_module_debug` (or, for one in-memory source,
/// `compile_to_module_debug` with `SourceMap::single`).
pub fn build_binary_debug(
    module: &IrModule,
    source_map: &crate::compiler::SourceMap,
    output_path: &Path,
) -> Result<PathBuf, CodegenError> {
    build_debug(module, source_map, output_path, false)
}

/// [`build_binary_debug`] for a session of `iris dap`: the program also counts
/// its lines, so that the session can step backwards.
pub(crate) fn build_binary_for_session(
    module: &IrModule,
    source_map: &crate::compiler::SourceMap,
    output_path: &Path,
) -> Result<PathBuf, CodegenError> {
    build_debug(module, source_map, output_path, true)
}

fn build_debug(
    module: &IrModule,
    source_map: &crate::compiler::SourceMap,
    output_path: &Path,
    count_lines: bool,
) -> Result<PathBuf, CodegenError> {
    let link_libs: Vec<String> = module
        .extern_fns
        .iter()
        .filter_map(|e| e.link_lib.clone())
        .collect();
    let built = build_binary_impl_with(
        crate::codegen::llvm_ir::emit_llvm_ir_for_binary_debug(module, source_map, count_lines)?,
        output_path,
        None,
        link_libs,
        true,
        false,
    )?;
    // Apple's linker leaves DWARF in the object files, which the build
    // deletes; `dsymutil` collects it into a `.dSYM` bundle beside the binary
    // so lldb and gdb can still find it.
    if cfg!(target_os = "macos") {
        match Command::new("dsymutil").arg(&built).status() {
            Ok(status) if status.success() => {}
            Ok(status) => eprintln!(
                "iris_codegen: dsymutil exited with {status}; the binary has no line tables"
            ),
            Err(error) => eprintln!(
                "iris_codegen: dsymutil unavailable ({error}); the binary has no line tables"
            ),
        }
    }
    Ok(built)
}

/// `self_contained` leaves out optional libraries found on the machine (such
/// as OpenBLAS), so the binary depends on nothing beyond the system and its
/// own declared `link` libraries.
fn build_binary_impl_with(
    llvm_ir: String,
    output_path: &Path,
    target: Option<&str>,
    link_libs: Vec<String>,
    debug: bool,
    self_contained: bool,
) -> Result<PathBuf, CodegenError> {
    build_binary_impl_with_options(
        llvm_ir,
        output_path,
        target,
        link_libs,
        debug,
        self_contained,
        &NativeBuildOptions::default(),
    )
}

fn build_binary_impl_with_options(
    llvm_ir: String,
    output_path: &Path,
    target: Option<&str>,
    link_libs: Vec<String>,
    debug: bool,
    self_contained: bool,
    opts: &NativeBuildOptions,
) -> Result<PathBuf, CodegenError> {
    let output_path_buf = if output_path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(output_path))
            .unwrap_or_else(|_| output_path.to_path_buf())
    } else {
        output_path.to_path_buf()
    };
    let output_path = output_path_buf.as_path();
    let resolved_target = resolve_target_triple(target);

    // WASM compilation path — uses WASI sysroot + wasi-libc + compiler-rt.
    if resolved_target.contains("wasm32") {
        return build_wasm_binary_impl(&llvm_ir, output_path, &resolved_target);
    }

    if !llvm_ir.contains("define i32 @main(") {
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: "no entry point (define main() or a zero-argument function) for native binary"
                .into(),
        });
    }

    // 1. LLVM IR already emitted.

    // 2. Set up a per-call temp directory so parallel builds don't collide.
    // Derive from output_path's stem and add timestamp + pid to avoid collisions.
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("iris_build");
    let build_id = format!("{}_{}_{}_bld", stem, std::process::id(), now_nanos);
    let tmp_dir = std::env::temp_dir().join(build_id);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("failed to create temp dir '{}': {}", tmp_dir.display(), e),
    })?;
    // Removes the directory on every exit path, success or error.
    let _build_dir_guard = BuildDirGuard(tmp_dir.clone());

    // `IRIS_SANITIZE=address` (or any `-fsanitize=` value) builds the
    // runtime from source and the program with that sanitizer, for Linux and
    // macOS targets. CI runs the differential tester and the corpus this way.
    let sanitize = sanitizer_from_env();
    if let Some(ref s) = sanitize {
        if resolved_target.contains("windows") {
            return Err(CodegenError::Unsupported {
                backend: "binary".into(),
                detail: format!(
                    "IRIS_SANITIZE={s} is supported for Linux and macOS targets, not {resolved_target}"
                ),
            });
        }
    }
    let llvm_ir = match sanitize {
        Some(ref s) if s.split(',').any(|k| k == "address") => mark_sanitize_address(&llvm_ir),
        _ => llvm_ir,
    };

    // Another function than `main` could be called by what is linked in.
    let code = match opts.code {
        _ if debug || sanitize.is_some() || !opts.extra_objects.is_empty() => ProgramCode::All,
        code => code,
    };
    let part_lines = match code {
        ProgramCode::InParts => part_lines(),
        _ => usize::MAX,
    };
    let mut parts = match code {
        ProgramCode::All => None,
        _ => crate::codegen::parts::split(&llvm_ir, part_lines),
    };
    let llvm_ir = match &mut parts {
        Some(parts) if parts.len() == 1 => parts.remove(0),
        _ => llvm_ir,
    };
    let parts = parts.filter(|parts| !parts.is_empty());

    // 3. Write LLVM IR.
    let ll_path = tmp_dir.join("module.ll");
    std::fs::write(&ll_path, &llvm_ir).map_err(|e| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("failed to write LLVM IR to '{}': {}", ll_path.display(), e),
    })?;

    // Preferred path: this compiler embeds runtime objects prebuilt for the
    // target, so no C compiler is needed at all. Anything present here was
    // verified by the build script to come from the current C sources.
    let prebuilt = if sanitize.is_some() {
        None
    } else {
        find_prebuilt_runtime(&resolved_target)
    };
    // The prebuilt objects are kept in a cache keyed by the runtime sources
    // and written once, and the C sources are written only when the runtime
    // is compiled here. Staging both into every build's directory -- about
    // 1.4 MB in 14 files, each scanned on Windows -- was a third of the time of
    // building a small program.
    let prebuilt_dir = prebuilt.and_then(prebuilt_object_dir);
    let write_sources = prebuilt_dir.is_none();

    // 4. Write embedded runtime sources (only when compiling the runtime).
    let h_path = tmp_dir.join("iris_runtime.h");
    let c_path = tmp_dir.join("iris_runtime.c");
    let onnx_h_path = tmp_dir.join("onnx_shim.h");
    let onnx_c_path = tmp_dir.join("onnx_shim.c");
    let tf_c_path = tmp_dir.join("tf_shim.c");
    let pytorch_cpp_path = tmp_dir.join("pytorch_shim.cpp");
    write_source(write_sources, &h_path, RUNTIME_H_SRC).map_err(|e| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("failed to write runtime header: {}", e),
    })?;
    write_source(write_sources, &c_path, RUNTIME_C_SRC).map_err(|e| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("failed to write runtime C source: {}", e),
    })?;
    // The ML dynamic loader and the vendored ONNX C API header must sit next to
    // the shims: they are included by onnx_shim.c / tf_shim.c and resolved via
    // the `-I <tmp_dir>` already passed to every compile step below.
    let ml_dynload_h_path = tmp_dir.join("iris_ml_dynload.h");
    let ext_rt_h_path = tmp_dir.join("iris_ext_runtime.h");
    let crypto_h_path = tmp_dir.join("iris_crypto_ed25519.h");
    let ort_api_h_path = tmp_dir.join("onnxruntime_c_api.h");
    write_source(write_sources, &ml_dynload_h_path, ML_DYNLOAD_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write ML dynamic-loader header: {}", e),
        }
    })?;
    write_source(write_sources, &ext_rt_h_path, EXT_RUNTIME_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write extended runtime header: {}", e),
        }
    })?;
    write_source(write_sources, &crypto_h_path, CRYPTO_ED25519_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write crypto runtime header: {}", e),
        }
    })?;
    write_source(write_sources, &tmp_dir.join("iris_case.inc"), CASE_INC_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write the letter case table: {}", e),
        }
    })?;
    write_source(write_sources, &ort_api_h_path, ONNXRUNTIME_C_API_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write vendored ONNX C API header: {}", e),
        }
    })?;
    write_source(write_sources, &onnx_h_path, ONNX_SHIM_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write ONNX shim header: {}", e),
        }
    })?;
    write_source(write_sources, &onnx_c_path, ONNX_SHIM_C_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write ONNX shim source: {}", e),
        }
    })?;
    write_source(write_sources, &tf_c_path, TF_SHIM_C_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write TensorFlow shim source: {}", e),
        }
    })?;
    write_source(write_sources, &pytorch_cpp_path, PYTORCH_SHIM_CPP_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write PyTorch shim source: {}", e),
        }
    })?;

    // ML compute kernels (conv2d, softmax, losses, optimizers, blocked matmul)
    let ml_h_path = tmp_dir.join("iris_ml_kernels.h");
    let ml_c_path = tmp_dir.join("iris_ml_kernels.c");
    write_source(write_sources, &ml_h_path, ML_KERNELS_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write ML kernels header: {}", e),
        }
    })?;
    write_source(write_sources, &ml_c_path, ML_KERNELS_C_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to write ML kernels source: {}", e),
        }
    })?;

    // Locate compiler tools.
    // clang — compiles LLVM IR (.ll) to object files AND compiles the C
    //         runtime AND links the final binary (with -fuse-ld=lld).
    //         No GCC installation is required.
    let clang = find_clang();
    let msys2_inc = msys2_ucrt64_include();
    let msys2_lib = msys2_ucrt64_lib();
    let gcc_lib = msys2_gcc_lib();

    let mut target_args = vec!["-target".to_owned(), resolved_target.clone()];
    if resolved_target.contains("apple") {
        if let Some(sdk) = macos_sdk_path() {
            target_args.push("-isysroot".to_owned());
            target_args.push(sdk);
        }
    }
    let onnx_sdk = if let Ok(dir) = std::env::var("ONNXRUNTIME_DIR") {
        Some(PathBuf::from(dir))
    } else if Path::new("C:\\onnxruntime").exists() {
        Some(PathBuf::from("C:\\onnxruntime"))
    } else {
        None
    };
    let tf_sdk = if let Ok(dir) = std::env::var("TENSORFLOW_DIR") {
        Some(PathBuf::from(dir))
    } else if Path::new("C:\\tensorflow").exists() {
        Some(PathBuf::from("C:\\tensorflow"))
    } else {
        None
    };
    let libtorch_sdk = if resolved_target.contains("msvc") {
        if let Ok(dir) = std::env::var("LIBTORCH_DIR") {
            Some(PathBuf::from(dir))
        } else if Path::new("C:\\libtorch").exists() {
            Some(PathBuf::from("C:\\libtorch"))
        } else {
            None
        }
    } else {
        None
    };
    let openblas_dir = if self_contained {
        None
    } else if let Ok(dir) = std::env::var("OPENBLAS_DIR") {
        Some(PathBuf::from(dir))
    } else if Path::new("C:\\openblas").exists() {
        Some(PathBuf::from("C:\\openblas"))
    } else {
        None
    };
    let use_blas = openblas_dir.is_some()
        || !self_contained
            && std::env::var("IRIS_USE_BLAS")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
    // NOTE: IRIS_NATIVE_ML_BACKENDS no longer affects codegen. ONNX and
    // TensorFlow are always compiled in and resolved at runtime via dlopen, and
    // LibTorch is a separately built plugin. The SDK paths below are retained
    // only so `iris build-plugin torch` can find LibTorch, and so the ONNX DLL
    // can be staged next to the output binary as a convenience.
    if std::env::var("IRIS_NATIVE_ML_BACKENDS").is_ok() {
        eprintln!(
            "iris_codegen: note — IRIS_NATIVE_ML_BACKENDS is obsolete and ignored; \
             ML backends are now loaded at runtime"
        );
    }

    // 5a. Compile iris_runtime.c → iris_runtime.o using clang (cached).
    //     Cache lives next to the compiler binary or in ~/.iris/cache/.
    //     Invalidated when the compiler binary is newer than the cached .o.
    let obj_dir = prebuilt_dir.clone().unwrap_or_else(|| tmp_dir.clone());
    let rt_obj = obj_dir.join("iris_runtime.o");
    let compile_rt = |c_path: &Path, out_obj: &Path| -> Result<(), CodegenError> {
        let mut cmd = Command::new(&clang);
        configure_bundled_llvm_env(&mut cmd, &clang);
        cmd.args(&target_args);
        cmd.args([
            "-O2",
            "-c",
            path_str(c_path)?,
            "-o",
            path_str(out_obj)?,
            "-I",
            path_str(&tmp_dir)?,
            "-Wno-pragma-pack",
        ]);
        if !resolved_target.contains("msvc") {
            cmd.args(["-ffunction-sections", "-fdata-sections"]);
        }
        if let Some(ref s) = sanitize {
            cmd.arg(format!("-fsanitize={s}"));
            cmd.args(["-fno-omit-frame-pointer", "-g", "-DIRIS_SANITIZED"]);
        }
        // No -D<BACKEND>_ENABLED flags by default: ML backends are resolved at
        // runtime via dlopen (see iris_ml_dynload.h) so prebuilt iris_runtime.o
        // is byte-identical across targets. Users who want compile-time static
        // backend linking can opt in via `IRIS_ML_STATIC_LINK=1`.
        if MlLinkMode::from_env() == MlLinkMode::StaticDirect {
            cmd.arg("-DIRIS_ML_STATIC_LINK=1");
        }
        if resolved_target.contains("windows") && !resolved_target.contains("msvc") {
            if let Some(ref inc) = msys2_inc {
                cmd.arg("-I").arg(inc);
            }
        }
        let output = cmd.output().map_err(|e| CodegenError::ToolchainMissing {
            detail: format!("the C compiler '{}' could not be started ({})", clang, e),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(CodegenError::Unsupported {
                backend: "binary".into(),
                detail: format!(
                    "'{}' failed to compile iris_runtime.c (exit: {:?})\nstderr: {}\nstdout: {}",
                    clang,
                    output.status.code(),
                    stderr,
                    stdout
                ),
            });
        }
        Ok(())
    };
    if let Some(pre) = prebuilt {
        // No usable cache directory: stage the objects in this build's
        // directory, as before.
        if prebuilt_dir.is_none() {
            for (name, bytes) in pre.objects {
                std::fs::write(tmp_dir.join(name), bytes).map_err(|e| {
                    CodegenError::Unsupported {
                        backend: "binary".into(),
                        detail: format!("failed to write prebuilt object '{}': {}", name, e),
                    }
                })?;
            }
        }
        if verbose() {
            eprintln!(
                "iris_codegen: using prebuilt runtime objects for {} (no C compiler required)",
                resolved_target
            );
        }
    } else {
        let cache_dir = runtime_cache_dir();
        let cached_rt = cache_dir.join(runtime_cache_object_name(&resolved_target));
        if sanitize.is_some() {
            compile_rt(&c_path, &rt_obj)?;
        } else if !take_cached_object(Some(&cached_rt), &rt_obj) {
            compile_rt(&c_path, &rt_obj)?;
            // Populate the content-addressed cache atomically (best-effort).
            // An interrupted copy must not leave an object that a later
            // compiler invocation mistakes for valid.
            if let (Ok(()), Ok(bytes)) =
                (std::fs::create_dir_all(&cache_dir), std::fs::read(&rt_obj))
            {
                let _ = crate::run_cache::write_checked(&cached_rt, &bytes);
            }
        }
    }

    // 5b. Compile LLVM IR → module.o using clang (only clang understands .ll).
    let mut support_objs = vec![rt_obj.clone()];
    // The ONNX and TensorFlow shims compile against the vendored/hand-declared
    // ABI in iris_ml_dynload.h and resolve their libraries via dlopen, so they
    // need no SDK include paths and no -D switches.
    //
    // pytorch_shim.cpp is deliberately absent: LibTorch is C++, so it is built
    // as a separate C-ABI plugin library rather than linked into every binary.
    // See build_torch_plugin() and iris_torch_available() in iris_runtime.c.
    for (src, obj_name, backend_name) in [
        (&onnx_c_path, "onnx_shim.o", "ONNX shim"),
        (&tf_c_path, "tf_shim.o", "TensorFlow shim"),
        (&ml_c_path, "iris_ml_kernels.o", "ML kernels"),
    ] {
        let obj = obj_dir.join(obj_name);

        // Already written from the embedded prebuilt set — nothing to compile.
        if prebuilt.is_some() {
            support_objs.push(obj);
            continue;
        }

        // A source build can lack current prebuilts. Reuse the three support
        // objects just like the main runtime object. The source hash includes
        // their headers. External BLAS headers are outside that hash.
        let cached = if sanitize.is_none() && !use_blas {
            let key = format!(
                "runtime/{RUNTIME_SOURCES_HASH}/{obj_name}/{clang}/{target_args:?}/{msys2_inc:?}"
            );
            module_obj_cache_path(&key, &resolved_target, 2, false, None)
        } else {
            None
        };
        if take_cached_object(cached.as_deref(), &obj) {
            support_objs.push(obj);
            continue;
        }
        let mut shim_cmd = Command::new(&clang);
        shim_cmd.args(&target_args);
        shim_cmd.args([
            "-O2",
            "-c",
            path_str(src)?,
            "-o",
            path_str(&obj)?,
            "-I",
            path_str(&tmp_dir)?,
            "-Wno-pragma-pack",
        ]);
        if !resolved_target.contains("msvc") {
            shim_cmd.args(["-ffunction-sections", "-fdata-sections"]);
        }
        if resolved_target.contains("windows") && !resolved_target.contains("msvc") {
            if let Some(ref inc) = msys2_inc {
                shim_cmd.arg("-I").arg(inc);
            }
        }
        if let Some(ref s) = sanitize {
            shim_cmd.arg(format!("-fsanitize={s}"));
            shim_cmd.args(["-fno-omit-frame-pointer", "-g"]);
        }
        if backend_name == "ML kernels" && use_blas {
            shim_cmd.arg("-DIRIS_USE_BLAS");
            if let Some(ref dir) = openblas_dir {
                shim_cmd.arg("-I").arg(dir.join("include"));
            }
        }
        if backend_name == "ML kernels"
            && (resolved_target.contains("x86_64")
                || (resolved_target.is_empty() && cfg!(target_arch = "x86_64")))
            && std::env::var("IRIS_NO_AVX2").is_err()
        {
            shim_cmd.args(["-mavx2", "-mfma"]);
        }

        let shim_output = shim_cmd
            .output()
            .map_err(|e| CodegenError::ToolchainMissing {
                detail: format!(
                    "the C compiler '{}' could not be started for the {} ({})",
                    clang, backend_name, e
                ),
            })?;
        if !shim_output.status.success() {
            let stderr = String::from_utf8_lossy(&shim_output.stderr);
            let stdout = String::from_utf8_lossy(&shim_output.stdout);
            return Err(CodegenError::Unsupported {
                backend: "binary".into(),
                detail: format!(
                    "'{}' failed to compile {} (exit: {:?})\nstderr: {}\nstdout: {}",
                    clang,
                    backend_name,
                    shim_output.status.code(),
                    stderr,
                    stdout
                ),
            });
        }
        keep_object(&obj, cached.as_deref());
        support_objs.push(obj);
    }

    // Compile .ll -> .o.
    //
    // The LLVM C API is preferred: it needs no external compiler, which is what
    // lets `iris build` work on a machine with only LLVM installed. clang
    // remains the fallback.
    //
    // OPT-IN, via `IRIS_NO_CLANG=1`, and deliberately not the default.
    //
    // The handwritten binding's ABI and ownership bugs were fixed on
    // 2026-08-29, and emitted bytes are now checked for a real object header.
    // Clang stays the default until an LLVM-C host exercises the conditional
    // emission test and platform linker smoke test. See known-issues #45.
    //
    // There is a second reason for caution: the LLVM C API and TensorFlow both
    // embed LLVM, and loading both into one process can conflict.
    let mod_obj = tmp_dir.join("module.o");
    let compile_started = std::time::Instant::now();
    let no_clang = std::env::var("IRIS_NO_CLANG").is_ok() && sanitize.is_none();
    if no_clang && !crate::codegen::llvm_c_api::is_llvm_c_api_available() {
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: "IRIS_NO_CLANG is set, but no LLVM-C shared library is available".into(),
        });
    }
    // In process through LLVM-C when it is there, with the same optimisation
    // clang would apply -- about 15 ms for a small program where starting
    // clang costs 200. Clang still compiles debug (-g) and sanitizer builds,
    // and anything when IRIS_USE_CLANG is set.
    let opt_level: u8 = match std::env::var("IRIS_OPT_LEVEL").as_deref() {
        Ok("0") => 0,
        Ok("1") => 1,
        Ok("2") => 2,
        _ => 3,
    };
    let mut part_objs = Vec::new();
    if let Some(parts) = &parts {
        match compile_parts(parts, &tmp_dir, &resolved_target, opt_level) {
            Ok(objs) => part_objs = objs,
            Err(e) if verbose() => {
                eprintln!("iris_codegen: compiling the program whole, not in parts ({e})");
            }
            Err(_) => {}
        }
    }
    let in_parts = !part_objs.is_empty();
    let obj_cache_path = module_obj_cache_path(
        &llvm_ir,
        &resolved_target,
        opt_level,
        debug,
        sanitize.as_deref(),
    );
    if in_parts {
        // The first one stands for the module below.
        std::fs::rename(part_objs.remove(0), &mod_obj).map_err(|e| CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("failed to move an object file: {e}"),
        })?;
    }
    support_objs.append(&mut part_objs);
    if in_parts || take_cached_object(obj_cache_path.as_deref(), &mod_obj) {
        if verbose() && !in_parts {
            eprintln!("iris_codegen: reused cached module.o");
        }
    } else {
        let in_process = no_clang
            || (!debug
                && sanitize.is_none()
                && std::env::var_os("IRIS_USE_CLANG").is_none()
                && crate::codegen::llvm_c_api::is_llvm_c_api_available());
        let in_process_ok = in_process
            && match crate::codegen::llvm_c_api::compile_llvm_ir_to_executable_object(
                &llvm_ir,
                &mod_obj,
                &resolved_target,
                opt_level,
            ) {
                Ok(()) => true,
                // Required: report it. Otherwise clang gets the module instead.
                Err(e) if no_clang => return Err(e),
                Err(e) => {
                    if verbose() {
                        eprintln!("iris_codegen: in-process compile failed ({e}); using clang");
                    }
                    false
                }
            };
        if in_process_ok {
            warn_about_old_llvm(crate::codegen::llvm_c_api::loaded_llvm_version().ok());
            if verbose() {
                eprintln!("iris_codegen: compiled in process through LLVM-C");
            }
        } else {
            warn_about_old_llvm(version_of_clang(&clang));
            let opt_flag = match std::env::var("IRIS_OPT_LEVEL").as_deref() {
                _ if debug => "-O0",
                Ok("0") => "-O0",
                Ok("1") => "-O1",
                Ok("2") => "-O2",
                _ => "-O3",
            };
            let mut ir_cmd = Command::new(&clang);
            configure_bundled_llvm_env(&mut ir_cmd, &clang);
            ir_cmd.args(&target_args);
            ir_cmd.args([
                opt_flag,
                "-fvectorize",
                "-fslp-vectorize",
                "-c",
                path_str(&ll_path)?,
                "-o",
                path_str(&mod_obj)?,
                "-Wno-override-module",
            ]);
            if (resolved_target.contains("x86_64")
                || (resolved_target.is_empty() && cfg!(target_arch = "x86_64")))
                && std::env::var("IRIS_NO_AVX2").is_err()
            {
                ir_cmd.args(["-mavx2", "-mfma"]);
            }
            if let Some(ref s) = sanitize {
                ir_cmd.arg(format!("-fsanitize={s}"));
                ir_cmd.args(["-fno-omit-frame-pointer", "-g"]);
            }
            // clang missing altogether: LLVM-C can still emit the object.
            let ir_status = match ir_cmd.status() {
                Ok(status) => status,
                Err(e) => {
                    crate::codegen::llvm_c_api::compile_llvm_ir_to_object(
                        &llvm_ir,
                        &mod_obj,
                        Some(&resolved_target),
                    )
                    .map_err(|_| CodegenError::ToolchainMissing {
                        detail: format!(
                        "neither clang ('{}': {}) nor an LLVM-C library could compile the program",
                        clang, e
                    ),
                    })?;
                    std::process::ExitStatus::default()
                }
            };
            if !ir_status.success() && sanitize.is_some() {
                return Err(CodegenError::Unsupported {
                    backend: "binary".into(),
                    detail: format!(
                        "clang could not compile the module with IRIS_SANITIZE (exit: {:?})",
                        ir_status.code()
                    ),
                });
            }
            if !ir_status.success() {
                // Clang failed; try LLVM C API as a last resort.
                if let Err(e) = crate::codegen::llvm_c_api::compile_llvm_ir_to_object(
                    &llvm_ir,
                    &mod_obj,
                    Some(&resolved_target),
                ) {
                    return Err(CodegenError::Unsupported {
                        backend: "binary".into(),
                        detail: format!(
                        "both clang and LLVM C API failed to compile LLVM IR: {}. clang exit: {:?}",
                        e,
                        ir_status.code()
                    ),
                    });
                }
            }
        }
        keep_object(&mod_obj, obj_cache_path.as_deref());
    }

    // 6. Link module.o + iris_runtime.o → native binary.
    //    MinGW uses ld.lld directly with the MSYS2 UCRT startup objects and
    //    import libraries. Unix linking goes through clang because the compiler
    //    driver owns SDK/sysroot and default-library discovery.
    // `IRIS_NO_CLANG=1` requires both LLVM-C object emission and direct linking.
    // `IRIS_REQUIRE_DIRECT_LLD=1` is narrower: clang may emit objects, but must
    // not be used as the linker driver. CI uses it to ensure the direct-link
    // path cannot silently regress behind the clang fallback.
    if verbose() {
        eprintln!(
            "iris_codegen: compiled the program in {} ms",
            compile_started.elapsed().as_millis()
        );
    }
    let link_started = std::time::Instant::now();
    let require_direct_lld = no_clang || std::env::var("IRIS_REQUIRE_DIRECT_LLD").is_ok();
    let direct_mingw = resolved_target.contains("windows") && !resolved_target.contains("msvc");
    let link_result = if direct_mingw {
        if let Some(lld) = crate::codegen::build::find_lld() {
            link_with_lld(
                &lld,
                &resolved_target,
                &mod_obj,
                &support_objs,
                output_path,
                &target_args,
                &msys2_lib,
                &gcc_lib,
                &onnx_sdk,
                &tf_sdk,
                &libtorch_sdk,
                &openblas_dir,
                use_blas,
                &link_libs,
                opts,
            )
        } else {
            Err(CodegenError::Unsupported {
                backend: "binary".into(),
                detail: "ld.lld is not available for direct MinGW linking".into(),
            })
        }
    } else {
        Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("direct ld.lld is only supported for MinGW, not {resolved_target}"),
        })
    };

    let link_output = match link_result {
        Ok(()) => {
            if verbose() {
                eprintln!(
                    "iris_codegen: linked via ld.lld directly in {} ms",
                    link_started.elapsed().as_millis()
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(metadata) = std::fs::metadata(output_path) {
                    let mut perms = metadata.permissions();
                    perms.set_mode(0o755);
                    let _ = std::fs::set_permissions(output_path, perms);
                }
            }
            return Ok(output_path.to_path_buf());
        }
        Err(e) => {
            if require_direct_lld {
                return Err(CodegenError::Unsupported {
                    backend: "binary".into(),
                    detail: format!("direct ld.lld linking is required but failed: {}", e),
                });
            }
            // Direct ld.lld linking is only tried for MinGW; elsewhere clang
            // is simply the linker, which is not worth a message.
            if direct_mingw && verbose() {
                eprintln!(
                    "iris_codegen: ld.lld link failed ({}), falling back to clang",
                    e
                );
            }
            // Fallback: link via clang
            let mut link_cmd = Command::new(&clang);
            configure_bundled_llvm_env(&mut link_cmd, &clang);
            link_cmd.args(&target_args);
            if cfg!(target_os = "macos") || resolved_target.contains("apple") {
                link_cmd.args(["-O2", "-Wl,-dead_strip", path_str(&mod_obj)?]);
            } else {
                let lld_flag = if !resolved_target.contains("msvc") {
                    crate::codegen::build::find_lld()
                        .filter(|p| Path::new(p).is_file())
                        .map(|lld| format!("--ld-path={lld}"))
                        .unwrap_or_else(|| "-fuse-ld=lld".to_owned())
                } else {
                    "-fuse-ld=lld".to_owned()
                };
                link_cmd.args([lld_flag.as_str(), "-O2"]);
                if !resolved_target.contains("msvc") {
                    link_cmd.arg("-Wl,--gc-sections");
                }
                link_cmd.arg(path_str(&mod_obj)?);
            }
            for obj in &support_objs {
                link_cmd.arg(path_str(obj)?);
            }
            for obj in &opts.extra_objects {
                link_cmd.arg(path_str(obj)?);
            }
            link_cmd.args(["-o", path_str(output_path)?]);
            if opts.gui_subsystem && resolved_target.contains("windows") {
                if resolved_target.contains("msvc") {
                    link_cmd.args(["-Wl,/SUBSYSTEM:WINDOWS", "-Wl,/ENTRY:mainCRTStartup"]);
                } else {
                    link_cmd.args(["-mwindows", "-Wl,-e,mainCRTStartup"]);
                }
            }
            if !resolved_target.contains("windows") {
                for rpath in &opts.rpaths {
                    link_cmd.arg(format!("-Wl,-rpath,{rpath}"));
                }
            }
            if let Some(ref s) = sanitize {
                link_cmd.arg(format!("-fsanitize={s}"));
            }
            if !resolved_target.contains("msvc") && !resolved_target.contains("apple") {
                link_cmd.arg("-lm");
                if direct_mingw {
                    link_cmd.arg(format!("-l{}", mingw_pthread(msys2_lib.as_deref())));
                } else {
                    link_cmd.arg("-lpthread");
                }
            }
            if resolved_target.contains("windows") && !resolved_target.contains("msvc") {
                if let Some(ref lib) = msys2_lib {
                    link_cmd.arg(format!("-L{}", lib));
                }
                if let Some(ref lib) = gcc_lib {
                    link_cmd.arg(format!("-L{}", lib));
                }
            }
            // ONNX Runtime, TensorFlow and LibTorch are intentionally NOT linked.
            // They are resolved at runtime (dlopen) so that a binary which never
            // calls into ML does not require the libraries to be present, and so
            // that the runtime object stays SDK-independent.
            if use_blas {
                if let Some(ref dir) = openblas_dir {
                    link_cmd.arg(format!("-L{}", dir.join("lib").display()));
                }
                link_cmd.arg("-lopenblas");
            }
            let mut seen_libs = std::collections::HashSet::new();
            for lib in link_libs.iter().filter(|lib| {
                !(resolved_target.contains("apple") && matches!(lib.as_str(), "m" | "pthread"))
            }) {
                if seen_libs.insert(lib.as_str()) {
                    append_link_lib_arg(&mut link_cmd, lib);
                }
            }
            link_cmd.output()
        }
    };

    let link_output = match link_output {
        Ok(link_output) => link_output,
        Err(e) => {
            return Err(CodegenError::ToolchainMissing {
                detail: format!("the linker driver '{}' could not be started ({})", clang, e),
            })
        }
    };
    if !link_output.status.success() {
        let stderr = String::from_utf8_lossy(&link_output.stderr);
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!(
                "'{}' failed to link binary (exit: {:?})\n{}",
                clang,
                link_output.status.code(),
                stderr
            ),
        });
    }

    #[cfg(target_os = "macos")]
    if resolved_target.contains("apple") {
        let _ = Command::new("codesign")
            .args(["-s", "-", "-f", path_str(output_path)?])
            .output();
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(output_path) {
            let mut perms = metadata.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(output_path, perms);
        }
    }

    Ok(output_path.to_path_buf())
}

/// Delete a per-build temp directory once its outputs have been linked.
///
/// These directories hold `module.ll`, the staged C runtime sources and the
/// object files — tens of megabytes for a single build. Nothing removed them, and
/// `--emit eval` creates one per evaluated program, so a test run leaked one
/// directory per test: 2129 of them had accumulated on this machine, occupying
/// roughly 23 GB and eventually filling the disk, which fails builds in ways that
/// look nothing like a disk problem.
///
/// Best-effort by design: a build that succeeded must not be reported as failed
/// because cleanup could not run. Set `IRIS_KEEP_BUILD_DIR=1` to retain the
/// directory when inspecting generated IR or objects.
/// The sanitizer requested by `IRIS_SANITIZE` (`address`, `undefined`,
/// `address,undefined`, ...), passed to clang as `-fsanitize=<value>`.
fn sanitizer_from_env() -> Option<String> {
    std::env::var("IRIS_SANITIZE")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == ',' || c == '-')
        })
}

/// Mark every function definition `sanitize_address`: AddressSanitizer
/// instruments only functions carrying the attribute, which clang adds to C
/// functions but generated IR does not have.
fn mark_sanitize_address(ir: &str) -> String {
    let mut out = String::with_capacity(ir.len() + 4096);
    for line in ir.lines() {
        let trimmed = line.trim_end();
        if trimmed.starts_with("define ") && trimmed.ends_with('{') {
            let cut = [" section ", " personality ", " comdat"]
                .iter()
                .filter_map(|k| trimmed.find(k))
                .min()
                .unwrap_or(trimmed.len() - 1);
            out.push_str(trimmed[..cut].trim_end());
            out.push_str(" sanitize_address ");
            out.push_str(trimmed[cut..].trim_start());
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn cleanup_build_dir(tmp_dir: &std::path::Path) {
    if std::env::var("IRIS_KEEP_BUILD_DIR").is_ok() {
        eprintln!(
            "iris_codegen: keeping build dir {} (IRIS_KEEP_BUILD_DIR set)",
            tmp_dir.display()
        );
        return;
    }
    let _ = std::fs::remove_dir_all(tmp_dir);
}

/// Removes a build directory when it goes out of scope.
///
/// `build_binary_impl` returns early through `?` at roughly a dozen points — a
/// missing compiler, a clang failure, a link error. Cleaning up only on the
/// success paths therefore still leaked one directory per *failed* build, which a
/// test run produces plenty of. Tying removal to scope exit covers every path,
/// including the error ones, without threading cleanup through each `?`.
struct BuildDirGuard(PathBuf);

impl Drop for BuildDirGuard {
    fn drop(&mut self) {
        cleanup_build_dir(&self.0);
    }
}

/// Removes a temporary executable when it goes out of scope.
///
/// The eval path deleted its binary only after a successful run, so every
/// timeout or runtime failure left one behind — the same early-return leak as
/// the build directories, and the reason 34 stray executables survived a single
/// suite run. Honours `IRIS_KEEP_BUILD_DIR` for consistency with the directory
/// guard, since inspecting a failing binary is the same debugging task.
struct TempExeGuard(PathBuf);

impl Drop for TempExeGuard {
    fn drop(&mut self) {
        if std::env::var("IRIS_KEEP_BUILD_DIR").is_ok() {
            return;
        }
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The network calls that a program can reach. WASI preview 1 has no sockets,
/// so on `wasm32-wasip1` these are build errors rather than calls that always
/// fail.
pub(crate) fn reachable_network_calls(llvm_ir: &str) -> Vec<(String, String)> {
    reachable_calls(llvm_ir, |name| {
        (name.starts_with("iris_tcp_") || name.starts_with("iris_udp_") || name.starts_with("iris_http_"))
            // Report-only: no socket is touched (they answer "no TLS", 0).
            && name != "iris_http_tls_available"
            && name != "iris_http_last_status"
    })
}

/// The calls of functions that `wanted` accepts, where a program built from
/// `llvm_ir` can reach them from `main` (or a global constructor):
/// `(function, called)` pairs. Code nothing reaches -- a standard library's
/// unused HTTP helpers -- is not counted.
pub(crate) fn reachable_calls(
    llvm_ir: &str,
    wanted: impl Fn(&str) -> bool,
) -> Vec<(String, String)> {
    use std::collections::{HashMap, HashSet, VecDeque};

    /// Every `@name` an LLVM line refers to.
    fn refs(line: &str) -> Vec<String> {
        let bytes = line.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'@' {
                i += 1;
                continue;
            }
            i += 1;
            if bytes.get(i) == Some(&b'"') {
                let start = i + 1;
                let end = line[start..].find('"').map_or(line.len(), |e| start + e);
                out.push(line[start..end].to_owned());
                i = end + 1;
            } else {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || matches!(bytes[i], b'_' | b'.' | b'$' | b'-'))
                {
                    i += 1;
                }
                if i > start {
                    out.push(line[start..i].to_owned());
                }
            }
        }
        out
    }

    // Functions and globals, and what each refers to.
    let mut edges: HashMap<String, Vec<String>> = HashMap::new();
    let mut current: Option<String> = None;
    for line in llvm_ir.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("define ") {
            current = refs(rest).into_iter().next();
            if let Some(name) = &current {
                edges.entry(name.clone()).or_default();
            }
            continue;
        }
        if trimmed == "}" {
            current = None;
            continue;
        }
        if let Some(name) = &current {
            edges.entry(name.clone()).or_default().extend(refs(line));
        } else if trimmed.starts_with('@') {
            // A global's initializer: vtables, constructor lists.
            let mut names = refs(trimmed).into_iter();
            if let Some(global) = names.next() {
                edges.entry(global).or_default().extend(names);
            }
        }
    }

    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<String> = ["main", "llvm.global_ctors"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut found = Vec::new();
    while let Some(name) = queue.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        for callee in edges.get(&name).into_iter().flatten() {
            if wanted(callee) {
                let pair = (name.clone(), callee.clone());
                if !found.contains(&pair) {
                    found.push(pair);
                }
            } else if !seen.contains(callee) {
                queue.push_back(callee.clone());
            }
        }
    }
    found
}

/// Build a WASM binary using the WASI sysroot (wasi-libc + compiler-rt).
fn build_wasm_binary_impl(
    llvm_ir: &str,
    output_path: &Path,
    target: &str,
) -> Result<PathBuf, CodegenError> {
    // Determine P1 vs P2 target
    let is_p2 = target.contains("wasip2");
    if !is_p2 {
        let calls = reachable_network_calls(llvm_ir);
        if !calls.is_empty() {
            let list: Vec<String> = calls
                .iter()
                .map(|(f, c)| {
                    format!(
                        "`{}` calls `{c}`",
                        if f == "iris_main" || f == crate::codegen::llvm_ir::STARTED_MAIN {
                            "main"
                        } else {
                            f
                        }
                    )
                })
                .collect();
            return Err(CodegenError::TargetLacks {
                target: "wasm32-wasip1".into(),
                detail: format!(
                    "it uses the network, and WASI preview 1 has no sockets ({}). Build for \
                     `--target wasm32-wasip2` (WASI preview 2 has sockets), or natively",
                    list.join(", ")
                ),
            });
        }
    }

    // Locate the WASI sysroot.
    let sysroot = find_wasi_sysroot()?;
    let wasm_target = if is_p2 {
        "wasm32-wasip2"
    } else {
        "wasm32-wasip1"
    };
    let wasm_lib_subdir = if is_p2 {
        "wasm32-wasip2"
    } else {
        "wasm32-wasip1"
    };

    // Set up temp directory for build artifacts.
    let build_id = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| format!("{}_wasm", s))
        .unwrap_or_else(|| format!("iris_wasm_build_{}", std::process::id()));
    let tmp_dir = std::env::temp_dir().join(build_id);
    std::fs::create_dir_all(&tmp_dir).map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("failed to create temp dir '{}': {}", tmp_dir.display(), e),
    })?;
    // Same leak as the native path had; see BuildDirGuard.
    let _build_dir_guard = BuildDirGuard(tmp_dir.clone());

    let clang = find_clang();

    // Write LLVM IR to module.ll. Clang names a C `main(argc, argv)`
    // `__main_argc_argv` on WASI -- what wasi-libc's start code calls -- and
    // LLVM IR gets no such renaming, so without this `_start` found no `main`
    // and trapped.
    let llvm_ir = llvm_ir.replacen(
        "define i32 @main(i32 %argc, ptr %argv)",
        "define i32 @__main_argc_argv(i32 %argc, ptr %argv)",
        1,
    );
    let ll_path = tmp_dir.join("module.ll");
    std::fs::write(&ll_path, &llvm_ir).map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("failed to write LLVM IR to '{}': {}", ll_path.display(), e),
    })?;

    // Write embedded runtime sources
    let h_path = tmp_dir.join("iris_runtime.h");
    let ext_h_path = tmp_dir.join("iris_ext_runtime.h");
    let crypto_h_path = tmp_dir.join("iris_crypto_ed25519.h");
    let c_path = tmp_dir.join("iris_runtime.c");
    std::fs::write(&h_path, RUNTIME_H_SRC).map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("failed to write runtime header: {}", e),
    })?;
    std::fs::write(&ext_h_path, EXT_RUNTIME_H_SRC).map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("failed to write extended runtime header: {}", e),
    })?;
    std::fs::write(&crypto_h_path, CRYPTO_ED25519_H_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "wasm".into(),
            detail: format!("failed to write crypto runtime header: {}", e),
        }
    })?;
    std::fs::write(tmp_dir.join("iris_case.inc"), CASE_INC_SRC).map_err(|e| {
        CodegenError::Unsupported {
            backend: "wasm".into(),
            detail: format!("failed to write the letter case table: {}", e),
        }
    })?;
    std::fs::write(&c_path, RUNTIME_C_SRC).map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("failed to write runtime C source: {}", e),
    })?;

    // WASM compilation flags
    let wasi_defines = [
        "-D_POSIX_C_SOURCE=200809L",
        "-D_WASI_EMULATED_SIGNAL",
        "-D_WASI_EMULATED_PROCESS_CLOCKS",
        "-D_WASI_EMULATED_GETPID",
    ];
    let sysroot_opt = format!("--sysroot={}", sysroot.display());
    let inc_opt = format!("-I{}", tmp_dir.display());

    // Step 1: Compile iris_runtime.c → iris_runtime.o
    let rt_obj = tmp_dir.join("iris_runtime.o");
    let mut rt_cmd = std::process::Command::new(&clang);
    rt_cmd.args([
        "-target",
        wasm_target,
        "-O2",
        "-c",
        path_str(&c_path)?,
        "-o",
        path_str(&rt_obj)?,
        &inc_opt,
        &sysroot_opt,
    ]);
    if is_p2 {
        rt_cmd.arg("-D__wasip2__=1");
    }
    for def in &wasi_defines {
        rt_cmd.arg(def);
    }
    let rt_output = rt_cmd
        .output()
        .map_err(|e| CodegenError::ToolchainMissing {
            detail: format!(
                "the C compiler '{}' could not be started for WebAssembly ({})",
                clang, e
            ),
        })?;
    if !rt_output.status.success() {
        let stderr = String::from_utf8_lossy(&rt_output.stderr);
        return Err(CodegenError::Unsupported {
            backend: "wasm".into(),
            detail: format!(
                "'{}' failed to compile iris_runtime.c for WASM (exit: {:?})\nstderr: {}",
                clang,
                rt_output.status.code(),
                stderr,
            ),
        });
    }

    // Step 3: Link → .wasm (pass LLVM IR directly instead of pre-compiling to .o)
    let sysroot_lib = sysroot.join("lib").join(wasm_lib_subdir);
    let p1_lib_dir = sysroot.join("lib").join("wasm32-wasip1");
    let mut link_cmd = std::process::Command::new(&clang);
    link_cmd.args([
        "-target",
        wasm_target,
        "-O2",
        &sysroot_opt,
        "-nodefaultlibs",
        path_str(&ll_path)?, // LLVM IR directly (not pre-compiled)
        path_str(&rt_obj)?,  // C runtime object
    ]);
    // Add library paths
    link_cmd.arg(format!("-L{}", sysroot_lib.display()));
    if is_p2 {
        // P2 needs P1 lib dir for compiler-rt (not bundled in P2 sysroot)
        link_cmd.arg(format!("-L{}", p1_lib_dir.display()));
    }
    link_cmd.args([
        "-lc",
        "-lwasi-emulated-signal",
        "-lwasi-emulated-process-clocks",
        "-lclang_rt.builtins-wasm32",
        "-o",
        path_str(output_path)?,
    ]);
    let link_output = link_cmd.output().map_err(|e| CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: format!("'{}' link step could not start: {}", clang, e),
    })?;
    if !link_output.status.success() {
        let stderr = String::from_utf8_lossy(&link_output.stderr);
        return Err(CodegenError::Unsupported {
            backend: "wasm".into(),
            detail: format!(
                "'{}' failed to link WASM binary (exit: {:?})\n{}",
                clang,
                link_output.status.code(),
                stderr,
            ),
        });
    }

    // Step 4 (P2 only): Post-process with wasm-tools → P2 component
    if is_p2 {
        let wasm_tools = find_wasm_tools()?;
        let adapter = find_wasi_p2_adapter()?;
        let p2_output = tmp_dir.join("output.p2.wasm");

        let mut component_cmd = std::process::Command::new(&wasm_tools);
        component_cmd.args([
            "component",
            "new",
            path_str(output_path)?,
            "--adapt",
            path_str(&adapter)?,
            "-o",
            path_str(&p2_output)?,
        ]);
        let comp_output = component_cmd
            .output()
            .map_err(|e| CodegenError::Unsupported {
                backend: "wasm".into(),
                detail: format!("'{}' could not start: {}", wasm_tools.display(), e),
            })?;
        if !comp_output.status.success() {
            let stderr = String::from_utf8_lossy(&comp_output.stderr);
            return Err(CodegenError::Unsupported {
                backend: "wasm".into(),
                detail: format!(
                    "'{}' failed to convert WASM to P2 component (exit: {:?})\n{}",
                    wasm_tools.display(),
                    comp_output.status.code(),
                    stderr,
                ),
            });
        }
        // Replace the output with the P2 component
        std::fs::copy(&p2_output, output_path).map_err(|e| CodegenError::Unsupported {
            backend: "wasm".into(),
            detail: format!("failed to copy P2 component to output path: {}", e),
        })?;
    }

    Ok(output_path.to_path_buf())
}

/// Locate `wasm-tools` executable by searching IRIS install prefixes and PATH.
fn find_wasm_tools() -> Result<PathBuf, CodegenError> {
    if let Ok(path) = std::env::var("IRIS_WASM_TOOLS") {
        let p = PathBuf::from(&path);
        if p.is_file() {
            return Ok(p);
        }
    }
    let exe_name = if cfg!(windows) {
        "wasm-tools.exe"
    } else {
        "wasm-tools"
    };
    for prefix in install_prefix_dirs() {
        for cand in [
            prefix.join("bin").join(exe_name),
            prefix.join("sdks").join("wasm").join(exe_name),
            prefix.join("sdks").join("wasm").join("bin").join(exe_name),
            prefix.join("toolchain").join(exe_name),
        ] {
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    #[cfg(windows)]
    let search_cmd = "where";
    #[cfg(not(windows))]
    let search_cmd = "which";
    if let Ok(output) = std::process::Command::new(search_cmd)
        .arg("wasm-tools")
        .output()
    {
        if output.status.success() {
            let path_str = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !path_str.is_empty() {
                let p = PathBuf::from(&path_str);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Err(CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: "wasm-tools not found. Install via `iris setup wasm` or `cargo install wasm-tools` or set IRIS_WASM_TOOLS".into(),
    })
}

/// Locate the WASI P1→P2 adapter module.
fn find_wasi_p2_adapter() -> Result<PathBuf, CodegenError> {
    if let Ok(path) = std::env::var("IRIS_WASI_P2_ADAPTER") {
        let p = PathBuf::from(&path);
        if p.is_file() {
            return Ok(p);
        }
    }
    let mut candidates = Vec::new();
    for prefix in install_prefix_dirs() {
        candidates.push(prefix.join("toolchain").join("wasi_snapshot_preview1.wasm"));
        candidates.push(
            prefix
                .join("sdks")
                .join("wasm")
                .join("wasi_snapshot_preview1.wasm"),
        );
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".into());
    candidates.push(
        PathBuf::from(&home)
            .join("AppData")
            .join("Local")
            .join("Temp")
            .join("wasi_snapshot_preview1.wasm"),
    );
    candidates.push(
        PathBuf::from(&home)
            .join(".iris")
            .join("toolchain")
            .join("wasi_snapshot_preview1.wasm"),
    );
    candidates.push(PathBuf::from("wasi_snapshot_preview1.wasm"));
    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: "WASI P1→P2 adapter module not found. Download from https://github.com/bytecodealliance/wasmtime/releases and set IRIS_WASI_P2_ADAPTER".into(),
    })
}

/// Locate the WASI sysroot directory (contains wasi-libc, compiler-rt, etc.).
fn find_wasi_sysroot() -> Result<PathBuf, CodegenError> {
    let candidates: Vec<PathBuf> = {
        let mut c = Vec::new();
        if let Ok(v) = std::env::var("IRIS_WASI_SYSROOT") {
            if !v.is_empty() {
                c.push(PathBuf::from(v));
            }
        }
        for prefix in install_prefix_dirs() {
            c.push(prefix.join("toolchain").join("wasi-sysroot"));
            c.push(prefix.join("sdks").join("wasm").join("wasi-sysroot"));
            c.push(prefix.join("sdks").join("wasm"));
        }
        c
    };

    // Check each candidate for an actual sysroot version directory (e.g., wasi-sysroot-24.0)
    for base in &candidates {
        if !base.exists() {
            continue;
        }
        // Look for a versioned subdirectory or use the base itself
        if let Ok(entries) = std::fs::read_dir(base) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir()
                    && path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.starts_with("wasi-sysroot"))
                {
                    // Verify it has lib/wasm32-wasip1/libc.a
                    let libc = path.join("lib/wasm32-wasip1/libc.a");
                    if libc.exists() {
                        return Ok(path);
                    }
                }
            }
            // Also check the base itself
            let libc = base.join("lib/wasm32-wasip1/libc.a");
            if libc.exists() {
                return Ok(base.to_path_buf());
            }
        }
    }

    Err(CodegenError::Unsupported {
        backend: "wasm".into(),
        detail: "WASI sysroot not found. Install the WASI SDK (wasi-sysroot) to ~/.iris/toolchain/wasi-sysroot/ or set IRIS_WASI_SYSROOT".into(),
    })
}

pub(crate) fn resolve_target_triple(target: Option<&str>) -> String {
    match target {
        Some(t) => crate::codegen::llvm_ir::target_preset_to_triple(t).unwrap_or(t),
        None => crate::codegen::llvm_ir::native_target_triple(),
    }
    .to_owned()
}

/// Find clang — required for compiling LLVM IR, C code, and linking.
/// Search order: IRIS_CLANG env var, next to iris binary (bundled),
/// Inno Setup install dir, system LLVM, PATH.
pub(crate) fn find_clang() -> String {
    // Env-var override takes precedence over all automatic detection.
    if let Ok(v) = std::env::var("IRIS_CLANG") {
        if !v.is_empty() {
            return v;
        }
    }

    let mut candidates: Vec<String> = Vec::new();

    // 1. Installed / bundled IRIS prefixes (<prefix>/toolchain/llvm/bin/clang[.exe])
    let clang_name = if cfg!(target_os = "windows") {
        "clang.exe"
    } else {
        "clang"
    };
    for prefix in install_prefix_dirs() {
        candidates.push(
            prefix
                .join("toolchain")
                .join("llvm")
                .join("bin")
                .join(clang_name)
                .to_string_lossy()
                .into_owned(),
        );
    }

    #[cfg(target_os = "windows")]
    {
        // 2. Standalone LLVM version directories, newest supported first.
        candidates.push(r"C:\llvm-23.1.1\bin\clang.exe".into());
        candidates.push(r"C:\llvm-23\bin\clang.exe".into());
        candidates.push(r"C:\llvm-22\bin\clang.exe".into());
        candidates.push(r"C:\llvm-21\bin\clang.exe".into());
        candidates.push(r"C:\llvm-20\bin\clang.exe".into());
        candidates.push(r"C:\llvm-19\bin\clang.exe".into());
        candidates.push(r"C:\llvm-18\bin\clang.exe".into());

        // 4. System-wide LLVM installs (standard Inno Setup path)
        candidates.push(r"C:\Program Files\LLVM\bin\clang.exe".into());
        candidates.push(r"C:\Program Files (x86)\LLVM\bin\clang.exe".into());

        // 5. Legacy user-local fallback
        if let Ok(home) = std::env::var("USERPROFILE") {
            candidates.push(format!(r"{}\.iris\llvm\bin\clang.exe", home));
        }

        // 5. MSYS2-style paths (from MSYS2/MINGW shells)
        candidates.push("/c/Program Files/LLVM/bin/clang.exe".into());
    }

    #[cfg(target_os = "macos")]
    {
        // macOS: package-installed toolchain, Homebrew LLVM, Xcode CLT
        candidates.push("/usr/local/share/iris/toolchain/llvm/bin/clang".into());
        candidates.push("/opt/homebrew/opt/llvm/bin/clang".into());
        candidates.push("/usr/local/opt/llvm/bin/clang".into());
        candidates.push("/usr/bin/clang".into());
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(format!("{}/.iris/toolchain/llvm/bin/clang", home));
            candidates.push(format!("{}/.iris/llvm/bin/clang", home));
        }
    }

    #[cfg(target_os = "linux")]
    {
        // Linux: package-installed toolchain, then common distribution paths
        candidates.push("/usr/share/iris/toolchain/llvm/bin/clang".into());
        candidates.push("/usr/lib/llvm-23/bin/clang".into());
        candidates.push("/usr/lib/llvm-22/bin/clang".into());
        candidates.push("/usr/lib/llvm-21/bin/clang".into());
        candidates.push("/usr/lib/llvm-18/bin/clang".into());
        candidates.push("/usr/lib/llvm-17/bin/clang".into());
        candidates.push("/usr/bin/clang".into());
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(format!("{}/.iris/toolchain/llvm/bin/clang", home));
            candidates.push(format!("{}/.iris/llvm/bin/clang", home));
        }
    }

    for p in &candidates {
        if std::path::Path::new(p).exists() {
            return p.clone();
        }
    }
    // Fall back to PATH lookup.
    "clang".to_owned()
}

/// Locate the macOS SDK sysroot for clang when targeting Apple platforms.
fn macos_sdk_path() -> Option<String> {
    if let Ok(sdk) = std::env::var("SDKROOT") {
        let trimmed = sdk.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_dir() {
            return Some(trimmed.to_owned());
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = Command::new("xcrun").args(["--show-sdk-path"]).output() {
            if output.status.success() {
                let sdk = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !sdk.is_empty() && Path::new(&sdk).is_dir() {
                    return Some(sdk);
                }
            }
        }
        for candidate in [
            "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
            "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
        ] {
            if Path::new(candidate).is_dir() {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

/// Find `ld.lld` (LLVM linker) — used as a clang-free alternative for linking.
/// Search order mirrors `find_clang`: env var, exe-relative, Inno Setup, system LLVM, PATH.
pub(crate) fn find_lld() -> Option<String> {
    if let Ok(v) = std::env::var("IRIS_LD") {
        if !v.is_empty() && std::path::Path::new(&v).exists() {
            return Some(v);
        }
    }

    let exe_name = if cfg!(target_os = "windows") {
        "ld.lld.exe"
    } else {
        "ld.lld"
    };

    let mut candidates: Vec<String> = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(exe_name).to_string_lossy().into_owned());
        }
    }
    for prefix in install_prefix_dirs() {
        candidates.push(
            prefix
                .join("toolchain")
                .join("llvm")
                .join("bin")
                .join(exe_name)
                .to_string_lossy()
                .into_owned(),
        );
    }

    #[cfg(target_os = "windows")]
    {
        // Standalone LLVM version directories, newest supported first.
        candidates.push(format!(r"C:\llvm-23.1.1\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-23\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-22\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-21\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-20\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-19\bin\{}", exe_name));
        candidates.push(format!(r"C:\llvm-18\bin\{}", exe_name));
        // System-wide LLVM (standard Inno Setup path)
        candidates.push(format!(r"C:\Program Files\LLVM\bin\{}", exe_name));
        candidates.push(format!(r"C:\Program Files (x86)\LLVM\bin\{}", exe_name));
        if let Ok(home) = std::env::var("USERPROFILE") {
            candidates.push(format!(r"{}\.iris\toolchain\llvm\bin\{}", home, exe_name));
        }
        candidates.push(format!("/c/Program Files/LLVM/bin/{}", exe_name));
    }

    #[cfg(not(target_os = "windows"))]
    {
        candidates.push(format!(
            "/usr/local/share/iris/toolchain/llvm/bin/{}",
            exe_name
        ));
        candidates.push(format!("/opt/homebrew/opt/llvm/bin/{}", exe_name));
        candidates.push(format!("/usr/local/opt/llvm/bin/{}", exe_name));
        candidates.push(format!("/usr/lib/llvm-23/bin/{}", exe_name));
        candidates.push(format!("/usr/lib/llvm-22/bin/{}", exe_name));
        candidates.push(format!("/usr/lib/llvm-21/bin/{}", exe_name));
        candidates.push(format!("/usr/bin/{}", exe_name));
        if let Ok(home) = std::env::var("HOME") {
            candidates.push(format!("{}/.iris/toolchain/llvm/bin/{}", home, exe_name));
        }
    }

    for p in &candidates {
        if std::path::Path::new(p).exists() {
            return Some(p.clone());
        }
    }
    // A standalone LLVM install can be available only through PATH.
    // Ignore empty and relative entries when looking for a build tool.
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe_name))
        .find(|path| path.is_file())
        .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn configure_bundled_llvm_env(cmd: &mut std::process::Command, tool_path: &str) {
    let Some(lib_dir) = Path::new(tool_path)
        .parent()
        .and_then(|bin_dir| bin_dir.parent())
        .map(|root| root.join("lib"))
    else {
        return;
    };
    if !lib_dir.is_dir()
        || matches!(
            lib_dir.to_str(),
            Some("/usr/lib" | "/usr/local/lib" | "/lib")
        )
        || (!lib_dir.join("clang").is_dir() && !lib_dir.to_string_lossy().contains("llvm"))
    {
        return;
    }
    let var = if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    let mut paths = vec![lib_dir];
    if let Some(existing) = std::env::var_os(var) {
        for p in std::env::split_paths(&existing) {
            if !p.as_os_str().is_empty() && !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env(var, joined);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn configure_bundled_llvm_env(_cmd: &mut std::process::Command, _tool_path: &str) {}

/// Link object files into a native binary using `ld.lld` directly (no clang).
/// This is a best-effort function: if linking fails, the caller falls back to clang.
#[allow(clippy::too_many_arguments)]
fn link_with_lld(
    lld_path: &str,
    target_triple: &str,
    main_obj: &Path,
    support_objs: &[PathBuf],
    output: &Path,
    _target_args: &[String],
    msys2_lib: &Option<String>,
    gcc_lib: &Option<String>,
    _onnx_sdk: &Option<PathBuf>,
    _tf_sdk: &Option<PathBuf>,
    _libtorch_sdk: &Option<PathBuf>,
    openblas_dir: &Option<PathBuf>,
    use_blas: bool,
    link_libs: &[String],
    opts: &NativeBuildOptions,
) -> Result<(), CodegenError> {
    let mut cmd = std::process::Command::new(lld_path);
    configure_bundled_llvm_env(&mut cmd, lld_path);

    // Target-specific linking
    if target_triple.contains("windows") && !target_triple.contains("msvc") {
        // MinGW uses GNU-driver syntax. Startup and termination objects are
        // order-sensitive: crt2/crtbegin precede user objects and crtend is last.
        cmd.args(["-m", "i386pep", "-Bdynamic", "--gc-sections"]);
        if opts.gui_subsystem {
            cmd.args(["--subsystem", "windows", "-e", "mainCRTStartup"]);
        }
        cmd.arg("-o").arg(path_str(output)?);

        if msys2_lib.is_none() || gcc_lib.is_none() {
            return Err(CodegenError::Unsupported {
                backend: "binary".into(),
                detail: "direct MinGW linking requires the MSYS2 UCRT64 libraries and GCC runtime"
                    .into(),
            });
        }

        if let Some(ref lib) = msys2_lib {
            cmd.arg(format!("-L{}", lib));
            if let Some(root) = Path::new(lib).parent() {
                cmd.arg(format!(
                    "-L{}",
                    root.join("x86_64-w64-mingw32").join("lib").display()
                ));
                cmd.arg(format!(
                    "-L{}",
                    root.join("x86_64-w64-mingw32")
                        .join("mingw")
                        .join("lib")
                        .display()
                ));
            }
        }
        if let Some(ref lib) = gcc_lib {
            cmd.arg(format!("-L{}", lib));
        }

        if let Some(ref lib) = msys2_lib {
            let crt2 = Path::new(lib).join("crt2.o");
            if !crt2.exists() {
                return Err(CodegenError::Unsupported {
                    backend: "binary".into(),
                    detail: format!("MinGW startup object '{}' is missing", crt2.display()),
                });
            }
            cmd.arg(path_str(&crt2)?);
        }
        if let Some(ref gcc) = gcc_lib {
            let crt_begin = Path::new(gcc).join("crtbegin.o");
            if !crt_begin.exists() {
                return Err(CodegenError::Unsupported {
                    backend: "binary".into(),
                    detail: format!("MinGW startup object '{}' is missing", crt_begin.display()),
                });
            }
            cmd.arg(path_str(&crt_begin)?);
        }

        cmd.arg(path_str(main_obj)?);
        for obj in support_objs {
            cmd.arg(path_str(obj)?);
        }
        for obj in &opts.extra_objects {
            cmd.arg(path_str(obj)?);
        }
        append_optional_lld_libraries(&mut cmd, openblas_dir, use_blas, link_libs);
        append_mingw_default_libraries(&mut cmd, msys2_lib);

        if let Some(ref gcc) = gcc_lib {
            let crt_end = Path::new(gcc).join("crtend.o");
            if !crt_end.exists() {
                return Err(CodegenError::Unsupported {
                    backend: "binary".into(),
                    detail: format!(
                        "MinGW termination object '{}' is missing",
                        crt_end.display()
                    ),
                });
            }
            cmd.arg(path_str(&crt_end)?);
        }
    } else if target_triple.contains("msvc") {
        cmd.arg(path_str(main_obj)?);
        for obj in support_objs {
            cmd.arg(path_str(obj)?);
        }
        for obj in &opts.extra_objects {
            cmd.arg(path_str(obj)?);
        }
        cmd.arg("-o").arg(path_str(output)?);
        if opts.gui_subsystem {
            cmd.args(["/SUBSYSTEM:WINDOWS", "/ENTRY:mainCRTStartup"]);
        }
        // MSVC target — use lld-link compatible flags
        cmd.arg("/defaultlib:libcmt");
        cmd.arg("/defaultlib:oldnames");
    } else {
        cmd.arg(path_str(main_obj)?);
        for obj in support_objs {
            cmd.arg(path_str(obj)?);
        }
        for obj in &opts.extra_objects {
            cmd.arg(path_str(obj)?);
        }
        cmd.arg("-o").arg(path_str(output)?);
        for rpath in &opts.rpaths {
            cmd.args(["-rpath", rpath]);
        }
        // Linux/macOS: standard system libraries
        if !target_triple.contains("apple") {
            cmd.arg("--gc-sections");
        }
        cmd.arg("-lm");
        cmd.arg("-lpthread");
        append_optional_lld_libraries(&mut cmd, openblas_dir, use_blas, link_libs);
    }

    let output_result = cmd.output().map_err(|e| CodegenError::Unsupported {
        backend: "binary".into(),
        detail: format!("ld.lld could not start: {}", e),
    })?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!("ld.lld failed: {}", stderr),
        });
    }

    if !output.is_file() || std::fs::metadata(output).map(|m| m.len()).unwrap_or(0) == 0 {
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: format!(
                "ld.lld reported success but did not create a non-empty binary at '{}'",
                output.display()
            ),
        });
    }

    Ok(())
}

fn is_direct_link_input(lib: &str) -> bool {
    lib.contains('/')
        || lib.contains('\\')
        || lib.ends_with(".a")
        || lib.ends_with(".lib")
        || lib.ends_with(".o")
        || lib.ends_with(".obj")
        || lib.ends_with(".so")
        || lib.ends_with(".dylib")
}

fn append_link_lib_arg(cmd: &mut std::process::Command, lib: &str) {
    if is_direct_link_input(lib) {
        cmd.arg(lib);
    } else {
        cmd.arg(format!("-l{}", lib));
    }
}

fn append_optional_lld_libraries(
    cmd: &mut std::process::Command,
    openblas_dir: &Option<PathBuf>,
    use_blas: bool,
    link_libs: &[String],
) {
    if use_blas {
        if let Some(dir) = openblas_dir {
            cmd.arg(format!("-L{}", dir.join("lib").display()));
        }
        cmd.arg("-lopenblas");
    }
    let mut seen_libs = std::collections::HashSet::new();
    for lib in link_libs {
        if seen_libs.insert(lib.as_str()) {
            append_link_lib_arg(cmd, lib);
        }
    }
}

// Both the Clang driver and direct LLD must prefer the archive. An
// AppContainer cannot load a DLL from the host's MSYS2 installation.
fn mingw_pthread(lib: Option<&str>) -> &'static str {
    if lib.is_some_and(|path| Path::new(path).join("libwinpthread.a").is_file()) {
        ":libwinpthread.a"
    } else {
        "pthread"
    }
}

fn append_mingw_default_libraries(cmd: &mut std::process::Command, msys2_lib: &Option<String>) {
    let has_ucrt = msys2_lib
        .as_ref()
        .map(|lib| Path::new(lib).join("libucrt.a").is_file())
        .unwrap_or(false);
    let crt_lib = if has_ucrt { "ucrt" } else { "msvcrt" };
    let pthread = mingw_pthread(msys2_lib.as_deref());
    // The second MinGW/GCC group resolves dependencies introduced by the
    // Windows import libraries in the first group, matching clang's driver.
    for lib in [
        "mingw32", "gcc", "gcc_eh", "moldname", "mingwex", crt_lib, "advapi32", "shell32",
        "user32", "kernel32", pthread, "m", "mingw32", "gcc", "gcc_eh", "moldname", "mingwex",
        crt_lib, "kernel32",
    ] {
        cmd.arg(format!("-l{}", lib));
    }
}

/// Return the MinGW ucrt64 include path if it exists.
/// Windows-only: needed for cross-compiling to the windows-gnu target.
/// On Linux/macOS, system headers are used via clang's built-in paths.
pub(crate) fn msys2_ucrt64_include() -> Option<String> {
    #[cfg(not(target_os = "windows"))]
    {
        None
    }

    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<String> = Vec::new();

        for prefix in install_prefix_dirs() {
            candidates.push(
                prefix
                    .join("toolchain")
                    .join("ucrt64")
                    .join("include")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        candidates.push(r"C:\msys64\ucrt64\include".into());
        if let Ok(home) = std::env::var("USERPROFILE") {
            candidates.push(format!(r"{}\.iris\ucrt64\include", home));
        }
        candidates.push("/c/msys64/ucrt64/include".into());

        for p in &candidates {
            if std::path::Path::new(p.as_str()).exists() {
                return Some(p.clone());
            }
        }
        None
    }
}

/// Return the MinGW ucrt64 lib path if it exists (Windows-only).
pub(crate) fn msys2_ucrt64_lib() -> Option<String> {
    #[cfg(not(target_os = "windows"))]
    {
        None
    }

    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<String> = Vec::new();

        for prefix in install_prefix_dirs() {
            candidates.push(
                prefix
                    .join("toolchain")
                    .join("ucrt64")
                    .join("lib")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        candidates.push(r"C:\msys64\ucrt64\lib".into());
        if let Ok(home) = std::env::var("USERPROFILE") {
            candidates.push(format!(r"{}\.iris\ucrt64\lib", home));
        }
        candidates.push("/c/msys64/ucrt64/lib".into());

        for p in &candidates {
            if std::path::Path::new(p.as_str()).exists() {
                return Some(p.clone());
            }
        }
        None
    }
}

/// Return the GCC internal lib path (contains CRT start files like crtbegin.o,
/// libgcc.a) inside the MinGW ucrt64 tree (Windows-only).
pub(crate) fn msys2_gcc_lib() -> Option<String> {
    #[cfg(not(target_os = "windows"))]
    {
        None
    }

    #[cfg(target_os = "windows")]
    {
        let triple = "x86_64-w64-mingw32";
        let mut base_dirs: Vec<String> = Vec::new();

        for prefix in install_prefix_dirs() {
            base_dirs.push(
                prefix
                    .join("toolchain")
                    .join("ucrt64")
                    .join("lib")
                    .join("gcc")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        // System MSYS2
        base_dirs.push(r"C:\msys64\ucrt64\lib\gcc".into());
        // Legacy user-local
        if let Ok(home) = std::env::var("USERPROFILE") {
            base_dirs.push(format!(r"{}\.iris\ucrt64\lib\gcc", home));
        }
        base_dirs.push("/c/msys64/ucrt64/lib/gcc".into());

        for base in &base_dirs {
            let version_root = Path::new(base).join(triple);
            let Ok(entries) = std::fs::read_dir(&version_root) else {
                continue;
            };
            let mut versions: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir() && path.join("crtbegin.o").exists())
                .collect();
            versions.sort_by_key(|path| mingw_gcc_version_key(path));
            if let Some(path) = versions.into_iter().next_back() {
                return Some(path.to_string_lossy().into_owned());
            }
        }
        None
    }
}

#[cfg(any(target_os = "windows", test))]
fn mingw_gcc_version_key(path: &Path) -> Vec<u32> {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

/// Return a persistent cache directory for compiled C runtime objects.
/// Prefers a directory next to the compiler binary; falls back to ~/.iris/cache/.
fn runtime_cache_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("iris_cache");
            if candidate.exists() || std::fs::create_dir_all(&candidate).is_ok() {
                return candidate;
            }
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        let candidate = PathBuf::from(home).join(".iris").join("cache");
        if candidate.exists() || std::fs::create_dir_all(&candidate).is_ok() {
            return candidate;
        }
    }
    std::env::temp_dir().join("iris_cache")
}

/// Name a cached runtime object by both target and exact embedded C sources.
///
/// The former `iris_runtime.o` cache was shared by every target and considered
/// valid solely from filesystem mtimes. Restored CI caches could therefore
/// feed an older or wrong-architecture object into a native link. The source
/// hash is generated by the same build script that validates prebuilts.
fn runtime_cache_object_name(target: &str) -> String {
    let target = target
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect::<String>();
    format!("iris_runtime_{target}_{RUNTIME_SOURCES_HASH}.o")
}

/// Build the optional LibTorch plugin (`iris_torch_plugin`).
///
/// LibTorch exposes a C++ API, so unlike ONNX/TensorFlow it cannot be `dlopen`ed
/// directly from the runtime. Instead `pytorch_shim.cpp` — whose entry points are
/// already `extern "C"` — is compiled into a standalone shared library that links
/// LibTorch, and `iris_torch_available()` in the runtime resolves its four
/// symbols at first use.
///
/// This keeps `iris_runtime.o` free of any LibTorch reference, which is what
/// allows a single prebuilt runtime object to be shipped per target triple.
///
/// `libtorch_dir` defaults to `$LIBTORCH_DIR`, then `C:\libtorch`.
/// Returns the path to the produced shared library.
pub fn build_torch_plugin(
    libtorch_dir: Option<&Path>,
    output_dir: &Path,
) -> Result<PathBuf, CodegenError> {
    let sdk: PathBuf = match libtorch_dir {
        Some(p) => p.to_path_buf(),
        None => std::env::var("LIBTORCH_DIR")
            .map(PathBuf::from)
            .ok()
            .or_else(|| {
                let d = PathBuf::from(r"C:\libtorch");
                d.exists().then_some(d)
            })
            .ok_or_else(|| CodegenError::Unsupported {
                backend: "torch-plugin".into(),
                detail: "LibTorch not found — set LIBTORCH_DIR to your install".into(),
            })?,
    };

    if !sdk.join("include").is_dir() {
        return Err(CodegenError::Unsupported {
            backend: "torch-plugin".into(),
            detail: format!(
                "'{}' does not look like a LibTorch install (no include/)",
                sdk.display()
            ),
        });
    }

    std::fs::create_dir_all(output_dir).map_err(CodegenError::Io)?;

    // Stage the sources the plugin needs: the shim itself plus the runtime
    // header it includes for IrisTensor.
    let src = output_dir.join("pytorch_shim.cpp");
    std::fs::write(&src, PYTORCH_SHIM_CPP_SRC).map_err(CodegenError::Io)?;
    std::fs::write(output_dir.join("iris_runtime.h"), RUNTIME_H_SRC).map_err(CodegenError::Io)?;

    let lib_name = if cfg!(target_os = "windows") {
        "iris_torch_plugin.dll"
    } else if cfg!(target_os = "macos") {
        "libiris_torch_plugin.dylib"
    } else {
        "libiris_torch_plugin.so"
    };
    let out = output_dir.join(lib_name);

    let include = format!("-I{}", path_str(output_dir)?);
    compile_with_libtorch(
        &sdk,
        &src,
        &out,
        &["-shared", "-DLIBTORCH_ENABLED", &include],
    )?;
    Ok(out)
}

/// Compile one C++ file against the LibTorch in `sdk` and link it to `out`: a
/// program, or a library with `-shared` among the `extra` arguments.
#[doc(hidden)]
pub fn compile_with_libtorch(
    sdk: &Path,
    src: &Path,
    out: &Path,
    extra: &[&str],
) -> Result<(), CodegenError> {
    let clang = find_clang();
    let failed = |detail: String| CodegenError::Unsupported {
        backend: "torch-plugin".into(),
        detail,
    };
    // Older releases do not promise to compile as C++20, newer ones demand it.
    for standard in ["-std=c++17", "-std=c++20"] {
        let mut cmd = Command::new(&clang);
        cmd.args(["-O2", "-x", "c++", standard]).args(extra);
        if cfg!(target_env = "msvc") {
            // The Windows LibTorch SDK uses the shared MSVC runtime (/MD).
            cmd.arg("-fms-runtime-lib=dll");
        }
        cmd.arg(path_str(src)?).args(["-o", path_str(out)?]);
        cmd.arg("-I").arg(sdk.join("include"));
        cmd.arg("-I")
            .arg(sdk.join("include/torch/csrc/api/include"));
        cmd.arg(format!("-L{}", sdk.join("lib").display()));
        cmd.args(["-ltorch", "-ltorch_cpu", "-lc10"]);
        if !cfg!(target_os = "windows") {
            cmd.arg("-lstdc++");
        }

        let output = cmd
            .output()
            .map_err(|e| failed(format!("'{clang}' could not start: {e}")))?;
        if output.status.success() {
            return Ok(());
        }
        let errors = String::from_utf8_lossy(&output.stderr);
        if standard == "-std=c++20" || !errors.contains("C++20") {
            return Err(failed(format!(
                "failed to build LibTorch plugin (exit {:?})\n{errors}",
                output.status.code(),
            )));
        }
    }
    unreachable!("the last standard returns")
}

/// Emit LLVM IR text suitable for native binary compilation.
///
/// This is identical to `emit_llvm_ir` but provides a clear name for the
/// binary code-generation path.
pub fn emit_binary_ir(module: &IrModule) -> Result<String, CodegenError> {
    crate::codegen::llvm_ir::emit_llvm_ir(module)
}

/// Returns the embedded C runtime source as a static string.
///
/// Useful for writing the runtime to disk in build scripts or tests.
pub fn runtime_c_source() -> &'static str {
    RUNTIME_C_SRC
}

/// Returns the embedded C runtime header as a static string.
pub fn runtime_h_source() -> &'static str {
    RUNTIME_H_SRC
}

/// Compile `llvm_ir` (from `emit_llvm_ir_for_library`), C sources and the
/// runtime into a shared library for the native target: a DLL (`.pyd`) on
/// Windows, `.so` / `.dylib` elsewhere. `c_sources` are (file name, text)
/// pairs compiled with `include_dirs` and `defines` beside the runtime's own
/// headers; `link_args` are added to the link.
pub(crate) fn build_shared_library(
    llvm_ir: &str,
    c_sources: &[(&str, &str)],
    include_dirs: &[PathBuf],
    defines: &[String],
    link_args: &[String],
    output: &Path,
) -> Result<PathBuf, CodegenError> {
    build_native_artifact(
        llvm_ir,
        c_sources,
        include_dirs,
        defines,
        link_args,
        output,
        true,
    )
}

/// `build_shared_library`, or, when not `shared`, an executable whose `main`
/// one of `c_sources` defines.
pub(crate) fn build_native_artifact(
    llvm_ir: &str,
    c_sources: &[(&str, &str)],
    include_dirs: &[PathBuf],
    defines: &[String],
    link_args: &[String],
    output: &Path,
    shared: bool,
) -> Result<PathBuf, CodegenError> {
    let fail = |detail: String| CodegenError::Unsupported {
        backend: "shared library".into(),
        detail,
    };
    let output = if output.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(output))
            .unwrap_or_else(|_| output.to_path_buf())
    } else {
        output.to_path_buf()
    };
    let target = resolve_target_triple(None);
    let windows_gnu = target.contains("windows") && !target.contains("msvc");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("iris_shlib_{}_{}", std::process::id(), stamp));
    std::fs::create_dir_all(&tmp)
        .map_err(|e| fail(format!("cannot create {}: {e}", tmp.display())))?;
    let _guard = BuildDirGuard(tmp.clone());

    let mut files: Vec<(&str, &str)> = vec![
        ("iris_runtime.h", RUNTIME_H_SRC),
        ("iris_ext_runtime.h", EXT_RUNTIME_H_SRC),
        ("iris_crypto_ed25519.h", CRYPTO_ED25519_H_SRC),
        ("iris_case.inc", CASE_INC_SRC),
        ("iris_runtime.c", RUNTIME_C_SRC),
        ("iris_ml_dynload.h", ML_DYNLOAD_H_SRC),
        ("onnxruntime_c_api.h", ONNXRUNTIME_C_API_H_SRC),
        ("onnx_shim.h", ONNX_SHIM_H_SRC),
        ("onnx_shim.c", ONNX_SHIM_C_SRC),
        ("tf_shim.c", TF_SHIM_C_SRC),
        ("iris_ml_kernels.h", ML_KERNELS_H_SRC),
        ("iris_ml_kernels.c", ML_KERNELS_C_SRC),
    ];
    files.extend_from_slice(c_sources);
    for (name, text) in &files {
        std::fs::write(tmp.join(name), text)
            .map_err(|e| fail(format!("cannot write {name}: {e}")))?;
    }
    let ll = tmp.join("module.ll");
    std::fs::write(&ll, llvm_ir).map_err(|e| fail(format!("cannot write module.ll: {e}")))?;

    let clang = find_clang();
    let mut target_args = vec!["-target".to_owned(), target.clone()];
    if target.contains("apple") {
        if let Some(sdk) = macos_sdk_path() {
            target_args.push("-isysroot".to_owned());
            target_args.push(sdk);
        }
    }
    let pic = !target.contains("windows");
    let x86 = target.contains("x86_64") && std::env::var("IRIS_NO_AVX2").is_err();
    let run = |cmd: &mut Command, what: &str| -> Result<(), CodegenError> {
        let out = cmd.output().map_err(|e| CodegenError::ToolchainMissing {
            detail: format!("the C compiler '{clang}' could not be started for {what} ({e})"),
        })?;
        if !out.status.success() {
            return Err(fail(format!(
                "{what} failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        Ok(())
    };

    let mut objects = Vec::new();
    for (name, _) in files.iter().filter(|(n, _)| n.ends_with(".c")) {
        let obj = tmp.join(format!("{name}.o"));
        let mut cmd = Command::new(&clang);
        cmd.args(&target_args)
            .args([
                "-O3",
                "-c",
                "-Wno-pragma-pack",
                "-Wno-deprecated-declarations",
            ])
            .arg(tmp.join(name))
            .arg("-o")
            .arg(&obj)
            .arg("-I")
            .arg(&tmp);
        if pic {
            cmd.arg("-fPIC");
        }
        if windows_gnu {
            if let Some(inc) = msys2_ucrt64_include() {
                cmd.arg("-I").arg(inc);
            }
        }
        if (*name == "iris_ml_kernels.c" || *name == "iris_shared_exports.c") && x86 {
            cmd.args(["-mavx2", "-mfma"]);
        }
        for dir in include_dirs {
            cmd.arg("-I").arg(dir);
        }
        cmd.args(defines);
        run(&mut cmd, &format!("compiling {name}"))?;
        objects.push(obj);
    }
    let module_obj = tmp.join("module.o");
    let mut cmd = Command::new(&clang);
    cmd.args(&target_args)
        .args(["-O3", "-c", "-Wno-override-module"])
        .arg(&ll)
        .arg("-o")
        .arg(&module_obj);
    if x86 {
        cmd.args(["-mavx2", "-mfma"]);
    }
    if pic {
        cmd.arg("-fPIC");
    }
    run(&mut cmd, "compiling the IRIS module")?;
    objects.insert(0, module_obj);

    if windows_gnu {
        // A DLL: MinGW's DLL start-up object and entry point.
        let lld = find_lld().ok_or_else(|| CodegenError::ToolchainMissing {
            detail: "ld.lld, to link a DLL".into(),
        })?;
        let msys2_lib = msys2_ucrt64_lib();
        let gcc_lib = msys2_gcc_lib();
        let (Some(lib), Some(gcc)) = (&msys2_lib, &gcc_lib) else {
            return Err(CodegenError::ToolchainMissing {
                detail: "the MSYS2 UCRT64 libraries and GCC runtime, to link a DLL".into(),
            });
        };
        let mut cmd = Command::new(&lld);
        if shared {
            cmd.args([
                "-m",
                "i386pep",
                "--shared",
                "-Bdynamic",
                "-e",
                "DllMainCRTStartup",
            ]);
        } else {
            cmd.args(["-m", "i386pep", "-Bdynamic"]);
        }
        cmd.arg("-o").arg(&output);
        cmd.arg(format!("-L{lib}"));
        if let Some(root) = Path::new(lib).parent() {
            cmd.arg(format!(
                "-L{}",
                root.join("x86_64-w64-mingw32").join("lib").display()
            ));
        }
        cmd.arg(format!("-L{gcc}"));
        cmd.arg(Path::new(lib).join(if shared { "dllcrt2.o" } else { "crt2.o" }));
        cmd.arg(Path::new(gcc).join("crtbegin.o"));
        cmd.args(&objects);
        cmd.args(link_args);
        append_mingw_default_libraries(&mut cmd, &msys2_lib);
        cmd.arg(Path::new(gcc).join("crtend.o"));
        let out = cmd
            .output()
            .map_err(|e| fail(format!("ld.lld could not start: {e}")))?;
        if !out.status.success() {
            return Err(fail(format!(
                "linking the DLL failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
    } else {
        let mut cmd = Command::new(&clang);
        cmd.args(&target_args);
        if shared {
            cmd.arg("-shared");
        }
        if !target.contains("apple") {
            cmd.arg("-fuse-ld=lld");
        }
        cmd.args(&objects).arg("-o").arg(&output).args(link_args);
        if !target.contains("apple") {
            cmd.args(["-lm", "-lpthread"]);
        }
        run(&mut cmd, "linking the shared library")?;
    }
    Ok(output)
}

/// The space that compiled programs may take in `~/.iris/cache/objs`.
const OBJECT_CACHE_BYTES: u64 = 512 << 20;

/// Copies the object kept at `cached` to `object`, if there is one.
fn take_cached_object(cached: Option<&Path>, object: &Path) -> bool {
    let Some(cached) = cached else {
        return false;
    };
    let found = crate::run_cache::read_checked(cached)
        .is_some_and(|bytes| std::fs::write(object, bytes).is_ok());
    if found {
        crate::run_cache::touch(cached);
    }
    found
}

/// Keeps `object` at `cached` for later builds, if it can.
fn keep_object(object: &Path, cached: Option<&Path>) {
    let Some((cached, folder)) = cached.and_then(|path| Some((path, path.parent()?))) else {
        return;
    };
    let _ = std::fs::create_dir_all(folder);
    if let Ok(bytes) = std::fs::read(object) {
        let _ = crate::run_cache::write_checked(cached, &bytes);
    }
    crate::run_cache::limit_folder(folder, OBJECT_CACHE_BYTES, 2000);
}

/// The size of the parts that a program is compiled in, in lines of LLVM IR.
/// `IRIS_PART_LINES` sets another one, to test the parts themselves.
fn part_lines() -> usize {
    let set = std::env::var("IRIS_PART_LINES").ok();
    set.and_then(|lines| lines.parse().ok()).unwrap_or(5000)
}

/// Compiles the parts of a program to object files in `folder`, as many at a
/// time as there are cores, except for those that were compiled before.
fn compile_parts(
    parts: &[String],
    folder: &Path,
    target: &str,
    opt_level: u8,
) -> Result<Vec<PathBuf>, CodegenError> {
    warn_about_old_llvm(crate::codegen::llvm_c_api::loaded_llvm_version().ok());
    use std::sync::atomic::{AtomicUsize, Ordering};
    if std::env::var_os("IRIS_USE_CLANG").is_some()
        || !crate::codegen::llvm_c_api::is_llvm_c_api_available()
    {
        return Err(CodegenError::Unsupported {
            backend: "binary".into(),
            detail: "only LLVM-C compiles parts".into(),
        });
    }
    let objects: Vec<PathBuf> = (0..parts.len())
        .map(|index| folder.join(format!("part{index}.o")))
        .collect();
    // The largest first, so that none is left over at the end.
    let mut order: Vec<usize> = (0..parts.len()).collect();
    order.sort_by_key(|index| std::cmp::Reverse(parts[*index].len()));
    let (next, reused) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let work = || -> Result<(), CodegenError> {
        while let Some(&index) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
            let (part, object) = (&parts[index], &objects[index]);
            let cached = module_obj_cache_path(part, target, opt_level, false, None);
            if take_cached_object(cached.as_deref(), object) {
                reused.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            crate::codegen::llvm_c_api::compile_llvm_ir_to_executable_object(
                part, object, target, opt_level,
            )?;
            keep_object(object, cached.as_deref());
        }
        Ok(())
    };
    let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
    let failed = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..cores.min(parts.len()))
            .map(|_| {
                std::thread::Builder::new()
                    // As much as the compiler itself runs on.
                    .stack_size(64 * 1024 * 1024)
                    .spawn_scoped(scope, work)
            })
            .collect();
        let ends = workers.into_iter().map(|worker| match worker {
            Ok(worker) => worker.join().unwrap_or_else(|panic| {
                std::panic::resume_unwind(panic);
            }),
            // The others do its share, unless none was started.
            Err(_) if next.load(Ordering::Relaxed) > 0 => Ok(()),
            Err(_) => work(),
        });
        ends.collect::<Vec<_>>().into_iter().find_map(Result::err)
    });
    if verbose() {
        let (all, reused) = (parts.len(), reused.into_inner());
        eprintln!("iris_codegen: compiled {all} parts, {reused} of them reused");
    }
    failed.map_or(Ok(objects), Err)
}

fn module_obj_cache_key(
    llvm_ir: &str,
    target: &str,
    opt_level: u8,
    debug: bool,
    sanitize: Option<&str>,
) -> String {
    // What else changes the object for the same IR.
    let settings = [
        "IRIS_NO_AVX2",
        "IRIS_TARGET_CPU",
        "IRIS_TARGET_FEATURES",
        "IRIS_PASS_PIPELINE",
        "IRIS_USE_CLANG",
        "IRIS_NO_CLANG",
        "IRIS_CLANG",
        "IRIS_LLVM_C_API",
    ]
    .map(|name| std::env::var(name).ok());
    let input = format!(
        "iris={};target={target};opt={opt_level};debug={debug};san={};{settings:?}\n{llvm_ir}",
        env!("CARGO_PKG_VERSION"),
        sanitize.unwrap_or("")
    );
    crate::cache::sha256_hex(input.as_bytes())
}

fn module_obj_cache_path(
    llvm_ir: &str,
    target: &str,
    opt_level: u8,
    debug: bool,
    sanitize: Option<&str>,
) -> Option<PathBuf> {
    if std::env::var_os("IRIS_NO_CACHE").is_some() {
        return None;
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let key = module_obj_cache_key(llvm_ir, target, opt_level, debug, sanitize);
    Some(
        PathBuf::from(home)
            .join(".iris")
            .join("cache")
            .join("objs")
            .join(format!("{key}.obj")),
    )
}

#[cfg(test)]
mod direct_link_tests {
    use super::{mingw_gcc_version_key, runtime_cache_object_name, RUNTIME_SOURCES_HASH};
    use std::path::Path;

    #[test]
    fn an_old_llvm_is_pointed_out() {
        let version = |line| super::clang_version(line);
        let ours = version("clang version 23.1.1 (https://github.com/llvm/llvm-project 6dfe16)");
        assert_eq!(ours, Some((23, 1, 1)));
        assert_eq!(super::old_llvm((23, 1, 1)), None);
        assert_eq!(super::old_llvm((24, 0, 0)), None);
        let old = version("Ubuntu clang version 20.1.8 (0ubuntu4)").unwrap();
        assert!(super::old_llvm(old)
            .unwrap()
            .contains("20.1.8 is older than 23.1.1"));
        // Apple counts differently, and a line without a version says nothing.
        assert_eq!(version("Apple clang version 21.0.0 (clang-2100.0.1)"), None);
        assert_eq!(version("clang"), None);
    }

    #[test]
    fn mingw_uses_static_threads_when_the_archive_is_available() {
        let dir = std::env::temp_dir().join(format!("iris-pthread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("libwinpthread.a");
        std::fs::write(&archive, []).unwrap();
        assert_eq!(super::mingw_pthread(dir.to_str()), ":libwinpthread.a");
        std::fs::remove_file(archive).unwrap();
        assert_eq!(super::mingw_pthread(dir.to_str()), "pthread");
        assert_eq!(super::mingw_pthread(None), "pthread");
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn gcc_version_discovery_uses_numeric_order() {
        assert!(
            mingw_gcc_version_key(Path::new("15.2.0")) > mingw_gcc_version_key(Path::new("9.4.0"))
        );
        assert!(
            mingw_gcc_version_key(Path::new("14.10.1"))
                > mingw_gcc_version_key(Path::new("14.2.0"))
        );
    }

    #[test]
    fn runtime_cache_is_target_and_source_specific() {
        let windows = runtime_cache_object_name("x86_64-pc-windows-gnu");
        let linux = runtime_cache_object_name("x86_64-unknown-linux-gnu");
        assert_ne!(windows, linux);
        assert!(windows.contains(RUNTIME_SOURCES_HASH));
        assert!(!windows.contains('-'));
    }

    #[test]
    fn ml_link_mode_defaults_to_dynamic_and_supports_static_opt_in() {
        use super::MlLinkMode;
        assert_eq!(MlLinkMode::default(), MlLinkMode::DynamicDlopen);
        assert_eq!(MlLinkMode::from_flag(None), MlLinkMode::DynamicDlopen);
        assert_eq!(MlLinkMode::from_flag(Some("0")), MlLinkMode::DynamicDlopen);
        assert_eq!(MlLinkMode::from_flag(Some("1")), MlLinkMode::StaticDirect);
        assert_eq!(
            MlLinkMode::from_flag(Some("true")),
            MlLinkMode::StaticDirect
        );
    }

    #[test]
    fn module_obj_cache_key_varies_by_ir_target_and_opt_level() {
        use super::module_obj_cache_key;
        let k1 = module_obj_cache_key(
            "define i64 @main() { ret i64 0 }",
            "x86_64-pc-windows-gnu",
            3,
            false,
            None,
        );
        let k2 = module_obj_cache_key(
            "define i64 @main() { ret i64 1 }",
            "x86_64-pc-windows-gnu",
            3,
            false,
            None,
        );
        let k3 = module_obj_cache_key(
            "define i64 @main() { ret i64 0 }",
            "aarch64-unknown-linux-gnu",
            3,
            false,
            None,
        );
        let k4 = module_obj_cache_key(
            "define i64 @main() { ret i64 0 }",
            "x86_64-pc-windows-gnu",
            0,
            false,
            None,
        );
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        assert_eq!(
            k1,
            module_obj_cache_key(
                "define i64 @main() { ret i64 0 }",
                "x86_64-pc-windows-gnu",
                3,
                false,
                None
            )
        );
    }

    #[test]
    fn verbatim_prefix_is_dropped_where_an_ordinary_path_exists() {
        use std::path::PathBuf;
        assert_eq!(
            super::strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\a\prog.exe")),
            PathBuf::from(r"C:\Users\a\prog.exe")
        );
        assert_eq!(
            super::strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\srv\share\prog.exe")),
            PathBuf::from(r"\\srv\share\prog.exe")
        );
        // A verbatim path with no drive form, and ordinary paths, are kept.
        assert_eq!(
            super::strip_verbatim_prefix(PathBuf::from(r"\\?\Volume{1}\prog.exe")),
            PathBuf::from(r"\\?\Volume{1}\prog.exe")
        );
        assert_eq!(
            super::strip_verbatim_prefix(PathBuf::from("/tmp/prog")),
            PathBuf::from("/tmp/prog")
        );
    }
}
