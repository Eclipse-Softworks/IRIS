//! CLI argument parsing using clap derive.
//!
//! Exports `parse_args` (backward-compatible with the old signature),
//! `version_text`, `help_text`, and the `CliArgs` / `ParseArgsResult` types
//! used by `main.rs`.

use std::path::PathBuf;

use clap::parser::ValueSource;
use clap::{Args, Parser, Subcommand, ValueEnum};
use clap::{CommandFactory, FromArgMatches};

use crate::EmitKind;

// ---------------------------------------------------------------------------
// EmitKind as a clap ValueEnum (so --emit values are auto-validated)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EmitKindCli {
    Ir,
    Llvm,
    #[clap(name = "llvm-complete")]
    LlvmComplete,
    Cuda,
    #[clap(name = "cuda-ptx")]
    CudaPtx,
    Simd,
    Jit,
    #[clap(name = "pgo-instrument")]
    PgoInstrument,
    #[clap(name = "pgo-optimize")]
    PgoOptimize,
    Graph,
    Onnx,
    #[clap(name = "onnx-binary")]
    OnnxBinary,
    Eval,
    Binary,
    #[clap(name = "tensorrt")]
    TensorRt,
    #[clap(name = "python-ext")]
    PythonExt,
}

impl From<EmitKindCli> for EmitKind {
    fn from(val: EmitKindCli) -> Self {
        match val {
            EmitKindCli::Ir => EmitKind::Ir,
            EmitKindCli::Llvm => EmitKind::Llvm,
            EmitKindCli::LlvmComplete => EmitKind::LlvmComplete,
            EmitKindCli::Cuda => EmitKind::Cuda,
            EmitKindCli::CudaPtx => EmitKind::CudaPtx,
            EmitKindCli::Simd => EmitKind::Simd,
            EmitKindCli::Jit => EmitKind::Jit,
            EmitKindCli::PgoInstrument => EmitKind::PgoInstrument,
            EmitKindCli::PgoOptimize => EmitKind::PgoOptimize,
            EmitKindCli::Graph => EmitKind::Graph,
            EmitKindCli::Onnx => EmitKind::Onnx,
            EmitKindCli::OnnxBinary => EmitKind::OnnxBinary,
            EmitKindCli::Eval => EmitKind::Eval,
            EmitKindCli::Binary => EmitKind::Binary,
            EmitKindCli::TensorRt => EmitKind::TensorRt,
            EmitKindCli::PythonExt => EmitKind::PythonExt,
        }
    }
}

/// Output format for diagnostics (rustc-style human text vs. machine-readable json).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
pub enum ErrorFormatCli {
    #[default]
    Human,
    Json,
}

// ---------------------------------------------------------------------------
// Clap CLI definition
// ---------------------------------------------------------------------------

/// IRIS — Intermediate Representation for Intelligent Systems compiler.
#[derive(Parser)]
#[command(name = "iris", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// Output kind
    #[arg(long, value_enum, default_value_t = EmitKindCli::Ir)]
    pub emit: EmitKindCli,

    /// Write output to a file instead of stdout
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// Diagnostic error format (human or json)
    #[arg(long = "error-format", value_enum, default_value_t = ErrorFormatCli::Human, global = true)]
    pub error_format: ErrorFormatCli,

    /// Target preset/triple for LLVM and native builds
    #[arg(long = "target")]
    pub target: Option<String>,

    /// Dump IR to stderr after this pass
    #[arg(long = "dump-ir-after")]
    pub dump_ir_after: Option<String>,

    /// Legacy interpreter guardrail (max steps, default: 1 000 000; none for `iris profile`)
    #[arg(long = "max-steps", default_value_t = DEFAULT_MAX_STEPS)]
    pub max_steps: usize,

    /// Interpreter call-depth guard.
    ///
    /// Default is well under the depth at which the interpreter exhausts its
    /// stack (~350 frames on a 64 MiB stack), so exceeding it produces a
    /// diagnostic instead of killing the process. Raise it if you need deeper
    /// recursion and accept the risk.
    #[arg(long = "max-depth", default_value_t = 250)]
    pub max_depth: usize,

    /// Disable incremental compilation cache
    #[arg(long = "no-cache", global = true)]
    pub no_cache: bool,

    /// Run with sandboxed security (deny fs/network/ffi/process)
    #[arg(long = "sandbox", global = true)]
    pub sandbox: bool,

    /// Require every effectful function to declare an `effect` clause that
    /// covers what it does; a violation fails the build
    #[arg(long = "strict-effects", global = true)]
    pub strict_effects: bool,

    /// Require affine moves for non-Copy values (the default)
    #[arg(long = "strict-ownership", global = true)]
    pub strict_ownership: bool,

    /// Native code: run element-wise `par for` bodies as explicit vector
    /// kernels (AVX2 on x86-64, NEON on AArch64) and enable LLVM's loop
    /// vectorizer on every other loop
    #[arg(long = "simd", global = true)]
    pub simd: bool,

    /// Native code: count how often each block runs; the program adds the
    /// counts to IRIS_PROFILE_FILE (default iris.profile) when it exits
    #[arg(long = "pgo-generate", global = true)]
    pub pgo_generate: bool,

    /// Native code: optimise with the profile a `--pgo-generate` build
    /// recorded (branch weights, entry counts, hot and cold code)
    #[arg(long = "pgo-use", global = true, value_name = "FILE")]
    pub pgo_use: Option<PathBuf>,

    /// ONNX and TensorRT: the model's trained parameters, a JSON object of
    /// `"layer.weight": nested lists` (else freshly initialised)
    #[arg(long = "weights", global = true, value_name = "FILE")]
    pub weights: Option<PathBuf>,

    /// Native code: run `par for` loops whose bodies work on numbers and
    /// tensors on the GPU (`cuda`: NVIDIA, through the CUDA driver)
    #[arg(long = "gpu", global = true, value_name = "API")]
    pub gpu: Option<String>,

    /// Native builds: emit DWARF debug info mapping machine code to IRIS
    /// source lines, compiled at -O0, for gdb/lldb/VS Code debugging
    #[arg(short = 'g', long = "debug", global = true)]
    pub debug: bool,

    /// Define a preprocessor symbol for `#ifdef`/`#if`, or with a value a
    /// macro the source's uses of NAME become (repeatable)
    #[arg(
        short = 'D',
        long = "define",
        global = true,
        value_name = "NAME[=VALUE]"
    )]
    pub defines: Vec<String>,

    /// Input file
    pub file: Option<PathBuf>,

    /// Arguments for the program, after `--` (`iris file.iris --emit eval
    /// -- a b`); the program sees them as `args()[1..]`
    #[arg(last = true)]
    pub program_args: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Build a native binary (same as --emit binary)
    Build {
        /// Input file
        file: Option<PathBuf>,
        /// Output file path
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Target triple (or native/wasm32/cortex-m4f/...)
        #[arg(long)]
        target: Option<String>,
        /// Build as a standalone Windows GUI executable (hides console window)
        #[arg(long, conflicts_with = "shared")]
        gui: bool,
        /// Build as a C-ABI native shared library (.dll / .so / .dylib) for ctypes/FFI callers
        #[arg(long, conflicts_with = "gui")]
        shared: bool,
    },
    /// Compile, bundle icons/native UI runtime, package, or install a standalone application
    Bundle(BundleArgs),
    /// Build and run the binary
    Run {
        /// Input file
        file: Option<PathBuf>,
        /// Output file path
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Target triple (or native/wasm32/cortex-m4f/...)
        #[arg(long)]
        target: Option<String>,
        /// Arguments for the program, after `--` (`iris run tool.iris -- a b`)
        #[arg(last = true)]
        program_args: Vec<String>,
    },
    /// Build an allocation-free bare-metal component bundle
    Embedded {
        /// Input file
        file: PathBuf,
        /// Hardware profile: arduino-uno, cortex-m4f, cortex-m33, esp32-c3, or esp32
        #[arg(long)]
        target: String,
        /// Output directory (defaults beside the input file)
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Zero-argument i64 entry function used by the board harness
        #[arg(long, default_value = "main")]
        entry: String,
    },
    /// Evaluate and hot-swap an evolved policy, or a whole program, through
    /// seven gates
    Evolve {
        /// Trusted baseline IRIS source
        #[arg(long)]
        baseline: PathBuf,
        /// Candidate IRIS source to validate and promote
        #[arg(long)]
        candidate: PathBuf,
        /// JSON canary cases for a policy: `[{ "input": i64, "expected": i64 }]`
        /// for the `i64` ABI, `[{ "inputs": [f64, ...], "expected": f64 }]` for
        /// `f64:N`, `[{ "input": {field: value, ...}, "expected": {...} }]` for
        /// `record`
        #[arg(long)]
        cases: Option<PathBuf>,
        /// Evolve a whole program instead: its `iris-evolution-program/2`
        /// manifest (gateways), judged by --scenarios; program state is handed
        /// over from the live generation
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// JSON scenarios for --manifest: `[{ "name": ..., "state": {...},
        /// "steps": [{ "gateway": ..., "input": ..., "expected": ... }] }]`
        #[arg(long)]
        scenarios: Option<PathBuf>,
        /// Required test of a program (`() -> i64`, must return 0);
        /// repeatable, default `test_program`
        #[arg(long = "test")]
        test: Vec<String>,
        /// Scenario steps on which a program must do better than the one it
        /// replaces; 0 accepts one that does as well
        #[arg(long = "min-improved-steps", default_value_t = 1)]
        min_improved_steps: usize,
        /// Trusted constitution text whose hash is pinned below
        #[arg(long)]
        constitution: PathBuf,
        /// Expected lowercase SHA-256 of the constitution file
        #[arg(long = "constitution-sha256")]
        constitution_sha256: String,
        /// Append-only JSONL decision log
        #[arg(long)]
        audit: PathBuf,
        /// Independently protected audit-head checkpoint (required)
        #[arg(long = "audit-head")]
        audit_head: PathBuf,
        /// Lowest constitution-approved output (an integer for `i64`, a
        /// number for `f64:N`); unbounded when omitted
        #[arg(long = "min-output", allow_hyphen_values = true)]
        min_output: Option<String>,
        /// Highest constitution-approved output; unbounded when omitted
        #[arg(long = "max-output", allow_hyphen_values = true)]
        max_output: Option<String>,
        /// Policy ABI: `i64` for `(i64) -> i64`, `f64:N` for `N` f64 inputs
        /// returning f64 (1 <= N <= 8), or `record` for a record of f64, i64
        /// and bool fields in and out
        #[arg(long, default_value = "i64")]
        abi: String,
        /// Constitution bound on one output field of a `record` policy,
        /// `FIELD=MIN:MAX` (either side may be empty); repeatable. The
        /// --min-output/--max-output range applies to every numeric field.
        #[arg(long = "bound", allow_hyphen_values = true)]
        bound: Vec<String>,
        /// Require the IR-level allocation-free proof for the policy's call graph
        #[arg(long = "require-allocation-free")]
        require_allocation_free: bool,
        /// Where candidate code runs during validation: `sandbox` (native
        /// build inside the worker sandbox; fails closed where no sandbox is
        /// enforced) or `interpreter`
        #[arg(long = "validate", default_value = "sandbox")]
        validate: String,
        #[command(flatten)]
        judging: JudgeArgs,
        #[command(flatten)]
        audit_trust: AuditTrustArgs,
    },
    /// Compile and atomically activate a whole program without behavioral gates
    #[command(name = "evolve-unrestricted")]
    EvolveUnrestricted {
        /// Candidate IRIS source
        #[arg(long)]
        candidate: PathBuf,
        /// `iris-evolution-program/2` manifest JSON
        #[arg(long)]
        manifest: PathBuf,
        /// Exact acknowledgement phrase printed in the command help
        #[arg(long = "acknowledge-unsafe")]
        acknowledge_unsafe: String,
    },
    /// Search for a policy by genetic programming, then optionally promote the
    /// winner through the seven gates
    #[command(name = "evolve-search")]
    EvolveSearch {
        /// Trusted baseline IRIS source (required with --promote)
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// JSON canary cases: `[{ "input": i64, "expected": i64 }]` for the
        /// `i64` ABI, `[{ "inputs": [f64, ...], "expected": f64 }]` for `f64:N`
        #[arg(long)]
        cases: PathBuf,
        /// Number of generations to evolve
        #[arg(long, default_value_t = 30)]
        generations: usize,
        /// Size of population
        #[arg(long = "pop-size", default_value_t = 50)]
        pop_size: usize,
        /// Mutation probability (0.0 to 1.0)
        #[arg(long = "mutation-rate", default_value_t = 0.3)]
        mutation_rate: f64,
        /// Crossover probability (0.0 to 1.0)
        #[arg(long = "crossover-rate", default_value_t = 0.7)]
        crossover_rate: f64,
        /// Tournament selection size
        #[arg(long = "tournament-size", default_value_t = 4)]
        tournament_size: usize,
        /// Elites preserved per generation
        #[arg(long = "elite-count", default_value_t = 2)]
        elite_count: usize,
        /// Maximum AST depth
        #[arg(long = "max-depth", default_value_t = 6)]
        max_depth: usize,
        /// Parsimony pressure weight per AST node
        #[arg(long = "parsimony-weight", default_value_t = 0.001)]
        parsimony_weight: f64,
        /// Optional target loss threshold to stop early
        #[arg(long = "target-loss")]
        target_loss: Option<f64>,
        /// Random number seed for reproducible evolution
        #[arg(long)]
        seed: Option<u64>,
        /// Output path for the evolved candidate IRIS source file
        #[arg(long = "out-candidate")]
        out_candidate: Option<PathBuf>,
        /// Automatically promote the winning candidate through the 7 gates
        #[arg(long)]
        promote: bool,
        /// Trusted constitution text (required if --promote)
        #[arg(long)]
        constitution: Option<PathBuf>,
        /// Expected SHA-256 of constitution (required if --promote)
        #[arg(long = "constitution-sha256")]
        constitution_sha256: Option<String>,
        /// Append-only JSONL decision log (required if --promote)
        #[arg(long)]
        audit: Option<PathBuf>,
        /// Independently protected audit-head checkpoint (required if --promote)
        #[arg(long = "audit-head")]
        audit_head: Option<PathBuf>,
        /// Lowest constitution-approved output (an integer for `i64`, a
        /// number for `f64:N`); unbounded when omitted
        #[arg(long = "min-output", allow_hyphen_values = true)]
        min_output: Option<String>,
        /// Highest constitution-approved output; unbounded when omitted
        #[arg(long = "max-output", allow_hyphen_values = true)]
        max_output: Option<String>,
        /// Policy ABI: `i64` searches integer genomes for `(i64) -> i64`;
        /// `f64:N` searches control laws over N f64 inputs (1 <= N <= 8)
        #[arg(long, default_value = "i64")]
        abi: String,
        #[command(flatten)]
        judging: JudgeArgs,
        #[command(flatten)]
        audit_trust: AuditTrustArgs,
    },
    /// Run a control loop whose controller evolves while it runs: candidates
    /// (and a background search's winner) are promoted through the seven
    /// gates between steps and rolled back on a field violation
    #[command(name = "evolve-live")]
    EvolveLive(EvolveLiveArgs),
    /// Serve a stateful program over HTTP and promote new versions of it
    /// while it runs, carrying its state over
    #[command(name = "evolve-serve")]
    EvolveServe(EvolveServeArgs),
    /// Run a service behind the autonomic daemon: a reverse proxy that
    /// measures it and applies the policy that best holds its SLA
    #[command(name = "service-daemon")]
    ServiceDaemon {
        /// The service, as an http:// URL (e.g. http://127.0.0.1:8080)
        #[arg(long)]
        upstream: String,
        /// The port clients reach the service through
        #[arg(long, default_value_t = 8088)]
        listen: u16,
        /// Monitoring intervals to run; 0 runs until stopped
        #[arg(long, default_value_t = 0)]
        ticks: usize,
        /// Length of a monitoring interval, in milliseconds
        #[arg(long = "tick-ms", default_value_t = 1000)]
        tick_ms: u64,
        /// In-flight requests from which the shedding policy answers 429
        #[arg(long = "max-inflight", default_value_t = 64)]
        max_inflight: usize,
        /// Target P99 SLA threshold in milliseconds
        #[arg(long = "target-p99", default_value_t = 15.0)]
        target_p99: f64,
        /// Maximum allowed error budget ratio
        #[arg(long = "error-budget", default_value_t = 0.01)]
        error_budget: f64,
        /// Print nothing while running
        #[arg(long)]
        headless: bool,
        /// Write the JSON audit ledger here (after every interval when
        /// running until stopped)
        #[arg(long)]
        audit: Option<PathBuf>,
        /// Serve the live dashboard and Prometheus metrics
        #[arg(long)]
        serve: bool,
        /// The dashboard and metrics port
        #[arg(long, default_value_t = 9090)]
        port: u16,
        /// PEM certificate chain for TLS termination
        #[arg(long = "tls-cert")]
        tls_cert: Option<PathBuf>,
        /// PEM private key for TLS termination
        #[arg(long = "tls-key")]
        tls_key: Option<PathBuf>,
        /// PEM client CA bundle to require mutual TLS (mTLS) on inbound connections
        #[arg(long = "tls-client-ca")]
        tls_client_ca: Option<PathBuf>,
        /// PEM CA bundle to verify https:// upstream certificates
        #[arg(long = "upstream-ca")]
        upstream_ca: Option<PathBuf>,
        /// Cached GET response TTL in milliseconds during degraded fallback (0 disables)
        #[arg(long = "cache-ttl-ms", default_value_t = 30000)]
        cache_ttl_ms: u64,
    },
    /// Inspect source through the compiler-hosted typed metaprogramming API
    Meta {
        /// Input IRIS source
        file: PathBuf,
        /// Emit optimized IR instead of the typed JSON analysis
        #[arg(long = "emit-ir")]
        emit_ir: bool,
    },
    /// Start an interactive REPL session
    Repl,
    /// Start the LSP server (JSON-RPC on stdin/stdout)
    Lsp {
        /// Accepted and ignored: stdio is the only transport this server has.
        ///
        /// `vscode-languageclient` appends `--stdio` to the server's argv
        /// whenever `TransportKind.stdio` is configured, so a server that
        /// rejects the flag exits 1 on spawn and the client reports
        /// `write EPIPE`. See known-issues #59.
        #[arg(long)]
        stdio: bool,
    },
    /// Start the DAP debug adapter (JSON-RPC on stdin/stdout)
    Dap {
        /// Accepted and ignored, for the same reason as `lsp --stdio`.
        #[arg(long)]
        stdio: bool,
    },
    /// Package manager commands (all remaining args passthrough)
    #[command(trailing_var_arg = true, override_help = crate::pkg::pkg_help_text())]
    Pkg {
        /// Subcommand and arguments for the package manager
        args: Vec<String>,
    },
    /// Generate IRIS FFI bindings from a C/C++ header (.h/.hpp)
    Bindgen {
        /// Input C/C++ header path
        header: PathBuf,
        /// Optional output .iris file path (defaults to stdout)
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Library name to emit in @link(lib = "...")
        #[arg(short = 'l', long = "lib")]
        lib: Option<String>,
        /// Treat header as C++ (namespaces, classes, templates, overloads)
        #[arg(long = "cpp")]
        cpp: bool,
        /// Add header include search directory
        #[arg(short = 'I', long = "include")]
        include_dirs: Vec<PathBuf>,
        /// Define preprocessor macro NAME or NAME=VALUE
        #[arg(short = 'D', long = "define")]
        defines: Vec<String>,
        /// Write an extern "C" .cpp wrapper shim for C++ APIs
        #[arg(long = "shim-out")]
        shim_out: Option<PathBuf>,
        /// Disable external clang/clang++ AST driver and use built-in parser
        #[arg(long = "no-clang")]
        no_clang: bool,
    },
    /// Run performance benchmarks
    Bench {
        /// Input file
        file: PathBuf,
        /// Number of measured iterations
        #[arg(
            short = 'n',
            long = "iterations",
            default_value_t = crate::bench::DEFAULT_ITERS
        )]
        iterations: usize,
    },
    /// Run a program in the interpreter and show the time, calls and instructions of each function
    Profile {
        /// Input file
        file: PathBuf,
        /// Write a flame graph (SVG) to this file
        #[arg(short = 's', long, value_name = "FILE")]
        svg: Option<PathBuf>,
        /// Write folded stacks to this file, for flamegraph.pl or speedscope
        #[arg(short = 'f', long, value_name = "FILE")]
        folded: Option<PathBuf>,
    },
    /// Discover and run test_ functions
    Test {
        /// Input file (optional — scans current directory)
        file: Option<PathBuf>,
        /// Filter tests by substring
        #[arg(long = "filter")]
        filter: Option<String>,
        /// Run only the test with this exact function name
        #[arg(long, conflicts_with = "filter")]
        exact: Option<String>,
        /// Disable colored output
        #[arg(long = "no-color")]
        no_color: bool,
    },
    /// Show detailed explanation for an error code
    Explain {
        /// Error code (e.g. E0100)
        code: Option<String>,
    },
    /// Self-upgrade the IRIS compiler
    Upgrade {
        /// Check for available updates without installing
        #[arg(short = 'c', long = "check")]
        check: bool,
        /// Skip confirmation prompts
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Force reinstall even if up-to-date
        #[arg(short = 'f', long = "force")]
        force: bool,
        /// Also download and refresh the bundled LLVM toolchain
        #[arg(long = "full")]
        full: bool,
    },
    /// Install a package or all dependencies from iris.toml
    Install {
        /// Git URL of a package to put in `iris_packages/`. Without it, this is `iris pkg install`
        url: Option<String>,
    },
    /// Download and configure toolchain dependencies (base, toolchain, ui, vscode, wasm, ml, all, list)
    Setup {
        /// Components to install: base (default), toolchain, ui (also the TLS and std.evolve
        /// libraries), vscode, wasm, ml, all, list
        components: Vec<String>,
        /// Target IRIS install root (defaults to ~/.iris or IRIS_HOME)
        #[arg(long = "dir")]
        dir: Option<PathBuf>,
        /// Skip confirmation prompts
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Reinstall even if already present
        #[arg(short = 'f', long = "force")]
        force: bool,
    },
    /// Generate HTML documentation from doc comments
    Docs {
        /// Input file
        file: Option<PathBuf>,
        /// Write output to a file instead of stdout
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
    },
    /// Find errors without building: every diagnostic, in every file given
    /// (a directory checks each .iris file under it; default: this directory)
    Check {
        /// Files or directories
        paths: Vec<PathBuf>,
    },
    /// Run, test or check again on every save
    Watch {
        /// The program (or directory) to watch
        file: PathBuf,
        /// Run `iris test` instead of `iris run`
        #[arg(long)]
        test: bool,
        /// Run `iris check` instead of `iris run`
        #[arg(long)]
        check: bool,
    },
    /// Check the toolchain IRIS needs, end to end, and say how to fix what is missing
    Doctor {
        /// Automatically install missing toolchain or UI components via `iris setup`
        #[arg(long = "fix")]
        fix: bool,
    },
    /// Create a project from a template: app, cli, server, ros2, controller, ui
    New {
        /// Template (app, cli, server, ros2, controller, ui); default app
        #[arg(default_value = "app")]
        template: String,
        /// Project name: the directory to create
        name: Option<String>,
    },
    /// Collect what is needed to report a compiler bug (nothing is sent)
    #[command(name = "bug-report")]
    BugReport {
        /// The program that shows the bug
        file: PathBuf,
        /// Where to write the report (defaults to iris-bug-report- followed by the timestamp)
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Also run the program, natively and in the interpreter
        #[arg(long)]
        run: bool,
    },
    /// Format IRIS source files
    Fmt {
        /// Input file (optional — formats all *.iris in current directory)
        file: Option<PathBuf>,
        /// Check if formatting is needed without modifying files (exit 1 if changes needed)
        #[arg(short = 'c', long = "check")]
        check: bool,
    },
    /// Generate shell completion scripts for bash, zsh, fish, or powershell
    Completions {
        /// Target shell: bash, zsh, fish, or powershell
        #[arg(value_enum)]
        shell: CompletionShellCli,
    },
}

/// Target shell for `iris completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShellCli {
    Bash,
    Zsh,
    Fish,
    #[clap(name = "powershell")]
    PowerShell,
}

impl From<CompletionShellCli> for crate::completions::ShellKind {
    fn from(val: CompletionShellCli) -> Self {
        match val {
            CompletionShellCli::Bash => crate::completions::ShellKind::Bash,
            CompletionShellCli::Zsh => crate::completions::ShellKind::Zsh,
            CompletionShellCli::Fish => crate::completions::ShellKind::Fish,
            CompletionShellCli::PowerShell => crate::completions::ShellKind::PowerShell,
        }
    }
}

/// Expose the underlying `clap::Command` definition for completion generation.
pub fn cli_command() -> clap::Command {
    Cli::command()
}

// ---------------------------------------------------------------------------
// Public API — backward-compatible with old parse_args signature
// ---------------------------------------------------------------------------

/// Fully-parsed CLI arguments for a compilation request.
#[derive(Debug)]
pub struct CliArgs {
    pub path: PathBuf,
    pub emit: EmitKind,
    pub output: Option<PathBuf>,
    pub run_after_build: bool,
    pub target: Option<String>,
    pub dump_ir_after: Option<String>,
    pub max_steps: usize,
    pub max_depth: usize,
    pub no_cache: bool,
    pub sandbox: bool,
    pub strict_effects: bool,
    pub strict_ownership: bool,
    pub simd: bool,
    pub pgo_generate: bool,
    pub pgo_use: Option<PathBuf>,
    pub weights: Option<PathBuf>,
    pub gpu: Option<String>,
    pub error_format: ErrorFormatCli,
    pub debug: bool,
    pub gui_subsystem: bool,
    pub shared_lib: bool,
    /// Arguments passed to the program itself (after `--`).
    pub program_args: Vec<String>,
}

/// Options for `iris bundle` (standalone compilation, packaging, and native installation).
#[derive(Args, Debug, Clone)]
pub struct BundleArgs {
    /// Entry `.iris` file or project directory containing `iris.toml` (defaults to `.`)
    pub file: Option<PathBuf>,
    /// Output bundle directory, `.zip`, `.iss`, `.app`, or `.AppDir` path
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,
    /// Package format (`auto`, `dir`, `zip`, `inno`, `app`, `appimage`)
    #[arg(long, default_value = "auto")]
    pub format: String,
    /// Custom application icon file (`.png`, `.ico`, or `.icns`)
    #[arg(long)]
    pub icon: Option<PathBuf>,
    /// Override display application title
    #[arg(long)]
    pub title: Option<String>,
    /// Override reverse-DNS application identifier
    #[arg(long)]
    pub identifier: Option<String>,
    /// Force GUI subsystem (no console window on Windows)
    #[arg(long, conflicts_with = "console")]
    pub gui: bool,
    /// Keep console subsystem even for UI applications
    #[arg(long)]
    pub console: bool,
    /// Install the bundled application onto the host system
    #[arg(long)]
    pub install: bool,
    /// Uninstall an installed IRIS application from `--install-dir` or default OS location
    #[arg(long)]
    pub uninstall: bool,
    /// Target directory when using `--install` or `--uninstall`
    #[arg(long = "install-dir")]
    pub install_dir: Option<PathBuf>,
    /// Skip creating OS Start Menu / Registry / `.desktop` shortcuts during `--install` / `--uninstall`
    #[arg(long = "no-register")]
    pub no_register: bool,
    /// Prefer release-built `iris_ui_host` library when staging
    #[arg(long)]
    pub release: bool,
}

/// Hardening options for evolution audit checkpoints (`--audit-head`).
#[derive(Args, Debug, Clone, Default)]
pub struct AuditTrustArgs {
    /// Shared secret for HMAC-SHA256 authenticated audit checkpoints
    /// (`iris-evolution-audit-head/2`); or set `IRIS_AUDIT_HMAC_KEY`
    #[arg(long = "audit-hmac-key")]
    pub audit_hmac_key: Option<String>,
    /// File containing the HMAC-SHA256 secret key; or set
    /// `IRIS_AUDIT_HMAC_KEY_FILE`
    #[arg(long = "audit-hmac-key-file")]
    pub audit_hmac_key_file: Option<PathBuf>,
    /// Secondary checkpoint file kept atomically in sync (repeatable); or set
    /// `IRIS_AUDIT_HEAD_MIRROR`
    #[arg(long = "audit-head-mirror")]
    pub audit_head_mirror: Vec<PathBuf>,
    /// Fail closed if `--audit-head` (or any mirror) resides in the same
    /// directory as `--audit`; or set `IRIS_AUDIT_REQUIRE_SEPARATE_DOMAIN=1`
    #[arg(long = "require-separate-audit-domain")]
    pub require_separate_audit_domain: bool,
}

/// Judging by the result: fresh tasks that no candidate can know.
#[derive(Args, Debug, Clone)]
pub struct JudgeArgs {
    /// IRIS program that sets fresh random tasks and gives the cost of the
    /// result (`begin`, `observe`, `advance`, `done`, `cost`); each candidate
    /// must solve them better than the running version
    #[arg(long)]
    pub judge: Option<PathBuf>,
    /// Expected lowercase SHA-256 of the judge file
    #[arg(long = "judge-sha256", requires = "judge")]
    pub judge_sha256: Option<String>,
    /// Fresh tasks for each candidate
    #[arg(long, requires = "judge", default_value_t = crate::evolution::judge::DEFAULT_TRIALS)]
    pub trials: usize,
    /// Repeat the tasks of an earlier run, whose seed is in the audit log;
    /// leave it out in service, where the tasks must stay secret
    #[arg(long = "trial-seed", requires = "judge")]
    pub trial_seed: Option<u64>,
}

impl JudgeArgs {
    /// The judge, when one was given.
    ///
    /// # Errors
    /// Says what is wrong with its file.
    pub fn load(&self) -> Result<Option<crate::evolution::judge::Judge>, String> {
        let Some(path) = &self.judge else {
            return Ok(None);
        };
        let named = |error: &dyn std::fmt::Display| format!("judge '{}': {error}", path.display());
        let source = std::fs::read_to_string(path).map_err(|e| named(&e))?;
        crate::evolution::judge::Judge::from_source(&source, self.judge_sha256.as_deref())
            .and_then(|judge| judge.with_trials(self.trials))
            .map(|judge| Some(judge.with_seed(self.trial_seed)))
            .map_err(|e| named(&e))
    }
}

/// Result of `parse_args` — backward-compatible with the old API.
/// `iris evolve-live`: a plant and controllers in IRIS, a loop on the host.
#[derive(Args, Debug, Clone)]
pub struct EvolveLiveArgs {
    /// The plant: `def plant(s: PlantInput) -> PlantState`, PlantInput with
    /// f64 fields position, velocity, force, dt and PlantState position, velocity
    #[arg(long)]
    pub plant: PathBuf,
    /// The controller installed first: `def policy(error: f64, velocity: f64) -> f64`
    #[arg(long)]
    pub baseline: PathBuf,
    /// A candidate controller, offered while the loop runs (repeatable, in order)
    #[arg(long = "candidate")]
    pub candidates: Vec<PathBuf>,
    /// Canary cases: `[{ "inputs": [error, velocity], "expected": force }]`
    #[arg(long)]
    pub cases: PathBuf,
    /// Trusted constitution text
    #[arg(long)]
    pub constitution: PathBuf,
    /// Expected lowercase SHA-256 of the constitution
    #[arg(long = "constitution-sha256")]
    pub constitution_sha256: String,
    /// Append-only JSONL decision log
    #[arg(long)]
    pub audit: PathBuf,
    /// Independently protected audit-head checkpoint
    #[arg(long = "audit-head")]
    pub audit_head: PathBuf,
    /// The actuator rating's lower bound (constitution)
    #[arg(long = "min-output", allow_hyphen_values = true)]
    pub min_output: f64,
    /// The actuator rating's upper bound (constitution)
    #[arg(long = "max-output", allow_hyphen_values = true)]
    pub max_output: f64,
    /// Comma-separated setpoints, each held for --hold seconds
    #[arg(
        long,
        value_delimiter = ',',
        allow_hyphen_values = true,
        default_value = "1.0"
    )]
    pub setpoints: Vec<f64>,
    /// Simulated seconds each setpoint is held
    #[arg(long, default_value_t = 8.0)]
    pub hold: f64,
    /// Control period, seconds
    #[arg(long, default_value_t = 0.02)]
    pub dt: f64,
    /// Simulated seconds between candidate offers
    #[arg(long = "offer-every", default_value_t = 4.0)]
    pub offer_every: f64,
    /// Also run the float search beside the loop and offer its winner
    #[arg(long)]
    pub search: bool,
    /// Fit on this disjoint data set and offer raw and bounded policies.
    /// Reserve --cases for the promotion gates only.
    #[arg(long, requires = "search")]
    pub training_cases: Option<PathBuf>,
    /// Search generations
    #[arg(long, default_value_t = 20)]
    pub generations: usize,
    /// Search population
    #[arg(long = "pop-size", default_value_t = 60)]
    pub pop_size: usize,
    /// Search seed, for a reproducible run
    #[arg(long)]
    pub seed: Option<u64>,
    /// Require the IR-level allocation-free proof of every promoted controller
    #[arg(long = "require-allocation-free")]
    pub require_allocation_free: bool,
    /// Pace the loop to the wall clock
    #[arg(long)]
    pub realtime: bool,
    /// A model of the plant that only computes, for the fresh trials and the
    /// watch after a swap; needed when the plant itself acts on the outside
    /// world, such as a robot
    #[arg(long)]
    pub model: Option<PathBuf>,
    /// Fresh random trials in which each candidate must get to the target
    /// better than the running controller; 0 for none
    #[arg(long, default_value_t = crate::evolution::judge::DEFAULT_TRIALS)]
    pub trials: usize,
    /// Repeat the trials of an earlier run, whose seed is in the audit log;
    /// leave it out in service, where the tasks must stay secret
    #[arg(long = "trial-seed")]
    pub trial_seed: Option<u64>,
    /// Do not undo a swap when the replaced controller would do better
    #[arg(long = "no-result-watch")]
    pub no_result_watch: bool,
    /// Maximum in-memory generations per slot (`N >= 1` or `unlimited`;
    /// default 8, or `IRIS_HOT_SWAP_RETENTION`)
    #[arg(long = "max-generations")]
    pub max_generations: Option<String>,
    /// External directory to durably archive generation records; or set
    /// `IRIS_HOT_SWAP_ARCHIVE_DIR`
    #[arg(long = "generation-archive")]
    pub generation_archive: Option<PathBuf>,
    #[command(flatten)]
    pub audit_trust: AuditTrustArgs,
    /// Bind address for the data-plane HTTP/TLS listener
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    /// Bind address for an isolated admin listener (requires --admin-port)
    #[arg(long = "admin-bind")]
    pub admin_bind: Option<String>,
    /// Dedicated port for control-plane endpoints (/upgrade, /rollback, /shutdown, /status)
    #[arg(long = "admin-port")]
    pub admin_port: Option<u16>,
    /// Write the bound admin port here once listening
    #[arg(long = "admin-port-file")]
    pub admin_port_file: Option<PathBuf>,
    /// Allow non-loopback binds without TLS and control-plane authentication
    #[arg(long = "allow-insecure-bind")]
    pub allow_insecure_bind: bool,
    /// PEM certificate chain for TLS/mTLS termination
    #[arg(long = "tls-cert")]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for TLS/mTLS termination
    #[arg(long = "tls-key")]
    pub tls_key: Option<PathBuf>,
    /// PEM CA bundle for mTLS client certificate verification
    #[arg(long = "tls-client-ca")]
    pub tls_client_ca: Option<PathBuf>,
    /// Require a valid client certificate on TLS connections
    #[arg(long = "require-client-cert")]
    pub require_client_cert: bool,
    /// Trusted Ed25519 control-plane verifying key (`key_id=hex` or `key_id=@path`)
    #[arg(long = "auth-ed25519-key")]
    pub auth_ed25519_keys: Vec<String>,
    /// Shared HMAC-SHA256 key file for control-plane signatures (`path` or `key_id=path`)
    #[arg(long = "auth-hmac-key-file")]
    pub auth_hmac_key_file: Option<String>,
    /// Allowed mTLS leaf certificate lowercase SHA-256 fingerprint (repeatable)
    #[arg(long = "auth-mtls-pin")]
    pub auth_mtls_pins: Vec<String>,
    /// Executable pure IRIS constitution file (`def check(gateway, input, output) -> bool`)
    #[arg(long = "constitution-iris")]
    pub constitution_iris: Option<PathBuf>,
    /// Idle keep-alive timeout in milliseconds
    #[arg(long = "keep-alive-timeout-ms", default_value_t = 30_000)]
    pub keep_alive_timeout_ms: u64,
    /// Disable the live post-activation watchdog auto-rollback
    #[arg(long = "no-watchdog")]
    pub no_watchdog: bool,
    /// Maximum rolling error rate before watchdog auto-rollback (`1.0` disables)
    #[arg(long = "watchdog-max-error-rate", default_value_t = 1.0)]
    pub watchdog_max_error_rate: f64,
    /// Maximum rolling p99 latency (ms) before watchdog auto-rollback (`0.0` disables)
    #[arg(long = "watchdog-max-p99-ms", default_value_t = 0.0)]
    pub watchdog_max_p99_ms: f64,
    /// Consecutive live traps/violations before watchdog auto-rollback
    #[arg(long = "watchdog-max-traps", default_value_t = 1)]
    pub watchdog_max_traps: u32,
    /// Execute promoted generations inside out-of-process OS sandbox workers
    #[arg(long = "live-sandbox")]
    pub live_sandbox: bool,
}

/// `iris evolve-serve`: a program's gateways over HTTP, upgradable in place.
#[derive(Args, Debug, Clone)]
pub struct EvolveServeArgs {
    /// Program manifest (`iris-evolution-program/2`): the gateways served
    #[arg(long)]
    pub manifest: PathBuf,
    /// The version served first
    #[arg(long)]
    pub baseline: PathBuf,
    /// Scenarios every upgrade is judged by
    #[arg(long)]
    pub scenarios: PathBuf,
    /// Required test function (repeatable); `test_program` when omitted
    #[arg(long = "test")]
    pub tests: Vec<String>,
    /// Scenario steps on which an upgrade must do better than the version it
    /// replaces; 0 accepts one that does as well
    #[arg(long = "min-improved-steps", default_value_t = 1)]
    pub min_improved_steps: usize,
    /// Trusted constitution text
    #[arg(long)]
    pub constitution: PathBuf,
    /// Expected lowercase SHA-256 of the constitution
    #[arg(long = "constitution-sha256")]
    pub constitution_sha256: String,
    /// Append-only JSONL decision log
    #[arg(long)]
    pub audit: PathBuf,
    /// Independently protected audit-head checkpoint
    #[arg(long = "audit-head")]
    pub audit_head: PathBuf,
    /// Lowest number allowed in any scenario result (constitution)
    #[arg(long = "min-output", allow_hyphen_values = true)]
    pub min_output: Option<f64>,
    /// Highest number allowed in any scenario result (constitution)
    #[arg(long = "max-output", allow_hyphen_values = true)]
    pub max_output: Option<f64>,
    /// Port on 127.0.0.1; 0 picks a free one
    #[arg(long, default_value_t = 8787)]
    pub port: u16,
    /// Write the bound port here once listening
    #[arg(long = "port-file")]
    pub port_file: Option<PathBuf>,
    /// Largest accepted request body, in bytes
    #[arg(long = "max-body", default_value_t = 1 << 20)]
    pub max_body: usize,
    /// Maximum in-memory generations per slot (`N >= 1` or `unlimited`;
    /// default 8, or `IRIS_HOT_SWAP_RETENTION`)
    #[arg(long = "max-generations")]
    pub max_generations: Option<String>,
    /// External directory to durably archive generation records; or set
    /// `IRIS_HOT_SWAP_ARCHIVE_DIR`
    #[arg(long = "generation-archive")]
    pub generation_archive: Option<PathBuf>,
    #[command(flatten)]
    pub judging: JudgeArgs,
    #[command(flatten)]
    pub audit_trust: AuditTrustArgs,
    /// Bind address for the data-plane HTTP/TLS listener
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    /// Bind address for an isolated admin listener (requires --admin-port)
    #[arg(long = "admin-bind")]
    pub admin_bind: Option<String>,
    /// Dedicated port for control-plane endpoints (/upgrade, /rollback, /shutdown, /status)
    #[arg(long = "admin-port")]
    pub admin_port: Option<u16>,
    /// Write the bound admin port here once listening
    #[arg(long = "admin-port-file")]
    pub admin_port_file: Option<PathBuf>,
    /// Allow non-loopback binds without TLS and control-plane authentication
    #[arg(long = "allow-insecure-bind")]
    pub allow_insecure_bind: bool,
    /// PEM certificate chain for TLS/mTLS termination
    #[arg(long = "tls-cert")]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for TLS/mTLS termination
    #[arg(long = "tls-key")]
    pub tls_key: Option<PathBuf>,
    /// PEM CA bundle for mTLS client certificate verification
    #[arg(long = "tls-client-ca")]
    pub tls_client_ca: Option<PathBuf>,
    /// Require a valid client certificate on TLS connections
    #[arg(long = "require-client-cert")]
    pub require_client_cert: bool,
    /// Trusted Ed25519 control-plane verifying key (`key_id=hex` or `key_id=@path`)
    #[arg(long = "auth-ed25519-key")]
    pub auth_ed25519_keys: Vec<String>,
    /// Shared HMAC-SHA256 key file for control-plane signatures (`path` or `key_id=path`)
    #[arg(long = "auth-hmac-key-file")]
    pub auth_hmac_key_file: Option<String>,
    /// Allowed mTLS leaf certificate lowercase SHA-256 fingerprint (repeatable)
    #[arg(long = "auth-mtls-pin")]
    pub auth_mtls_pins: Vec<String>,
    /// Executable pure IRIS constitution file (`def check(gateway, input, output) -> bool`)
    #[arg(long = "constitution-iris")]
    pub constitution_iris: Option<PathBuf>,
    /// Idle keep-alive timeout in milliseconds
    #[arg(long = "keep-alive-timeout-ms", default_value_t = 30_000)]
    pub keep_alive_timeout_ms: u64,
    /// Disable the live post-activation watchdog auto-rollback
    #[arg(long = "no-watchdog")]
    pub no_watchdog: bool,
    /// Maximum rolling error rate before watchdog auto-rollback (`1.0` disables)
    #[arg(long = "watchdog-max-error-rate", default_value_t = 1.0)]
    pub watchdog_max_error_rate: f64,
    /// Maximum rolling p99 latency (ms) before watchdog auto-rollback (`0.0` disables)
    #[arg(long = "watchdog-max-p99-ms", default_value_t = 0.0)]
    pub watchdog_max_p99_ms: f64,
    /// Consecutive live traps/violations before watchdog auto-rollback
    #[arg(long = "watchdog-max-traps", default_value_t = 1)]
    pub watchdog_max_traps: u32,
    /// Execute promoted generations inside out-of-process OS sandbox workers
    #[arg(long = "live-sandbox")]
    pub live_sandbox: bool,
}

const DEFAULT_MAX_STEPS: usize = 1_000_000;

#[derive(Debug)]
pub enum ParseArgsResult {
    Args(CliArgs),
    Help,
    /// `iris <command> --help`: that command's own help.
    HelpFor(String),
    Version,
    Check {
        paths: Vec<PathBuf>,
        json: bool,
    },
    Watch {
        file: PathBuf,
        test: bool,
        check: bool,
    },
    Doctor {
        fix: bool,
    },
    New {
        template: String,
        name: Option<String>,
    },
    BugReport {
        file: PathBuf,
        output: Option<PathBuf>,
        run: bool,
    },
    Repl,
    Lsp,
    Dap {
        sandbox: bool,
        strict_effects: bool,
    },
    Embedded {
        file: PathBuf,
        target: String,
        output: Option<PathBuf>,
        entry: String,
    },
    Evolve {
        baseline: PathBuf,
        candidate: PathBuf,
        cases: Option<PathBuf>,
        manifest: Option<PathBuf>,
        scenarios: Option<PathBuf>,
        test: Vec<String>,
        min_improved_steps: usize,
        constitution: PathBuf,
        constitution_sha256: String,
        audit: PathBuf,
        audit_head: PathBuf,
        min_output: Option<String>,
        max_output: Option<String>,
        abi: String,
        bound: Vec<String>,
        require_allocation_free: bool,
        validate: String,
        judging: JudgeArgs,
        audit_trust: AuditTrustArgs,
    },
    EvolveUnrestricted {
        candidate: PathBuf,
        manifest: PathBuf,
        acknowledge_unsafe: String,
    },
    EvolveLive(EvolveLiveArgs),
    EvolveServe(EvolveServeArgs),
    Bundle(BundleArgs),
    EvolveSearch {
        baseline: Option<PathBuf>,
        cases: PathBuf,
        generations: usize,
        pop_size: usize,
        mutation_rate: f64,
        crossover_rate: f64,
        tournament_size: usize,
        elite_count: usize,
        max_depth: usize,
        parsimony_weight: f64,
        target_loss: Option<f64>,
        seed: Option<u64>,
        out_candidate: Option<PathBuf>,
        promote: bool,
        constitution: Option<PathBuf>,
        constitution_sha256: Option<String>,
        audit: Option<PathBuf>,
        audit_head: Option<PathBuf>,
        min_output: Option<String>,
        max_output: Option<String>,
        abi: String,
        judging: JudgeArgs,
        audit_trust: AuditTrustArgs,
    },
    Meta {
        file: PathBuf,
        emit_ir: bool,
    },
    Pkg {
        /// Raw arguments after `pkg` subcommand
        args: Vec<String>,
    },
    Bindgen {
        header: PathBuf,
        output: Option<PathBuf>,
        lib: Option<String>,
        cpp: bool,
        include_dirs: Vec<PathBuf>,
        defines: Vec<String>,
        shim_out: Option<PathBuf>,
        no_clang: bool,
    },
    Bench {
        file: PathBuf,
        iterations: usize,
    },
    Profile {
        options: crate::profiler::ProfileOptions,
        program_args: Vec<String>,
        error_format: ErrorFormatCli,
    },
    Test {
        /// Input file (optional — scans current directory)
        file: Option<PathBuf>,
        /// Filter tests by substring
        filter: Option<String>,
        /// Run only the test with this exact function name
        exact: Option<String>,
        /// Disable colored output
        no_color: bool,
    },
    Explain(Option<String>),
    Upgrade {
        check: bool,
        yes: bool,
        force: bool,
        full: bool,
    },
    Install {
        url: Option<String>,
    },
    Setup {
        components: Vec<String>,
        dir: Option<PathBuf>,
        yes: bool,
        force: bool,
    },
    Fmt {
        file: Option<PathBuf>,
        check: bool,
    },
    Docs {
        file: Option<PathBuf>,
        output: Option<PathBuf>,
    },
    Completions(crate::completions::ShellKind),
    ServiceDaemon {
        upstream: String,
        listen: u16,
        ticks: usize,
        tick_ms: u64,
        max_inflight: usize,
        target_p99: f64,
        error_budget: f64,
        headless: bool,
        audit: Option<PathBuf>,
        serve: bool,
        port: u16,
        tls_cert: Option<PathBuf>,
        tls_key: Option<PathBuf>,
        tls_client_ca: Option<PathBuf>,
        upstream_ca: Option<PathBuf>,
        cache_ttl_ms: u64,
    },
}

/// Parses command-line arguments.
///
/// Uses `clap` internally, but returns the same `ParseArgsResult` enum
/// that `main.rs` already matches on.
/// The options every command accepts that change how programs are compiled
/// and run. The command line applies them before it starts any command: a
/// command that ignored one would, for example, run tests outside the sandbox
/// that `--sandbox` asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSettings {
    pub sandbox: bool,
    pub strict_effects: bool,
    pub simd: bool,
    pub pgo_generate: bool,
    pub pgo_use: Option<PathBuf>,
    pub weights: Option<PathBuf>,
    pub gpu: Option<String>,
    pub no_cache: bool,
    pub debug: bool,
    pub json_errors: bool,
    pub defines: Vec<String>,
}

impl RunSettings {
    /// The settings in `args`; the defaults when `args` is not a valid
    /// command line, which [`parse_args`] reports.
    pub fn from_args(args: &[String]) -> Self {
        let Ok(cli) = Cli::try_parse_from(args) else {
            return Self::default();
        };
        RunSettings {
            sandbox: cli.sandbox,
            strict_effects: cli.strict_effects,
            simd: cli.simd,
            pgo_generate: cli.pgo_generate,
            pgo_use: cli.pgo_use,
            weights: cli.weights,
            gpu: cli.gpu,
            no_cache: cli.no_cache,
            debug: cli.debug,
            json_errors: matches!(cli.error_format, ErrorFormatCli::Json),
            defines: cli.defines,
        }
    }

    /// The same settings as arguments, for a command that starts another
    /// `iris` (`iris watch`, `iris bug-report`).
    pub fn to_args(&self) -> Vec<std::ffi::OsString> {
        let mut out: Vec<std::ffi::OsString> = Vec::new();
        for (on, flag) in [
            (self.sandbox, "--sandbox"),
            (self.strict_effects, "--strict-effects"),
            (self.simd, "--simd"),
            (self.pgo_generate, "--pgo-generate"),
            (self.no_cache, "--no-cache"),
            (self.debug, "--debug"),
            (self.json_errors, "--error-format=json"),
        ] {
            if on {
                out.push(flag.into());
            }
        }
        for (path, flag) in [(&self.pgo_use, "--pgo-use"), (&self.weights, "--weights")] {
            if let Some(path) = path {
                out.push(flag.into());
                out.push(path.into());
            }
        }
        if let Some(gpu) = &self.gpu {
            out.push("--gpu".into());
            out.push(gpu.into());
        }
        for define in &self.defines {
            out.push(format!("--define={define}").into());
        }
        out
    }
}

pub fn parse_args(args: &[String]) -> Result<ParseArgsResult, String> {
    let parsed = Cli::command().try_get_matches_from(args).and_then(|found| {
        let steps = found.value_source("max_steps");
        let cli = Cli::from_arg_matches(&found).map_err(|e| e.format(&mut Cli::command()))?;
        Ok((cli, steps == Some(ValueSource::CommandLine)))
    });
    let (cli, steps_given) = match parsed {
        Ok(parsed) => parsed,
        Err(e) => {
            if e.kind() == clap::error::ErrorKind::DisplayHelp {
                // `iris <command> --help` (or `iris help <command>`) shows that
                // command's options; `iris --help` the overview.
                let named = args.iter().skip(1).any(|a| {
                    !a.starts_with('-')
                        && a != "help"
                        && Cli::command().find_subcommand(a).is_some()
                });
                if named {
                    return Ok(ParseArgsResult::HelpFor(e.render().to_string()));
                }
                return Ok(ParseArgsResult::Help);
            }
            if e.kind() == clap::error::ErrorKind::DisplayVersion {
                return Ok(ParseArgsResult::Version);
            }
            return Err(e.to_string());
        }
    };
    // `#ifdef WINDOWS`, `DEBUG` and `-D` symbols describe this build.
    crate::preprocessor::configure(cli.target.as_deref(), cli.debug, &cli.defines);

    match cli.command {
        Some(Command::Build {
            file,
            output,
            target,
            gui,
            shared,
        }) => {
            let path = file
                .or(cli.file)
                .ok_or_else(|| "no input file specified".to_owned())?;
            Ok(ParseArgsResult::Args(CliArgs {
                emit: EmitKind::Binary,
                path,
                output: output.or(cli.output),
                run_after_build: false,
                target: target.or(cli.target),
                dump_ir_after: cli.dump_ir_after,
                max_steps: cli.max_steps,
                max_depth: cli.max_depth,
                no_cache: cli.no_cache,
                sandbox: cli.sandbox,
                strict_effects: cli.strict_effects,
                strict_ownership: cli.strict_ownership,
                simd: cli.simd,
                pgo_generate: cli.pgo_generate,
                pgo_use: cli.pgo_use.clone(),
                weights: cli.weights.clone(),
                gpu: cli.gpu.clone(),
                error_format: cli.error_format,
                debug: cli.debug,
                gui_subsystem: gui,
                shared_lib: shared,
                program_args: cli.program_args.clone(),
            }))
        }
        Some(Command::Bundle(bundle)) => Ok(ParseArgsResult::Bundle(bundle)),
        Some(Command::Run {
            file,
            output,
            target,
            program_args,
        }) => {
            let path = file
                .or(cli.file)
                .ok_or_else(|| "no input file specified".to_owned())?;
            let program_args = if program_args.is_empty() {
                cli.program_args
            } else {
                program_args
            };
            Ok(ParseArgsResult::Args(CliArgs {
                emit: EmitKind::Binary,
                path,
                output: output.or(cli.output),
                run_after_build: true,
                target: target.or(cli.target),
                dump_ir_after: cli.dump_ir_after,
                max_steps: cli.max_steps,
                max_depth: cli.max_depth,
                no_cache: cli.no_cache,
                sandbox: cli.sandbox,
                strict_effects: cli.strict_effects,
                strict_ownership: cli.strict_ownership,
                simd: cli.simd,
                pgo_generate: cli.pgo_generate,
                pgo_use: cli.pgo_use.clone(),
                weights: cli.weights.clone(),
                gpu: cli.gpu.clone(),
                error_format: cli.error_format,
                debug: cli.debug,
                gui_subsystem: false,
                shared_lib: false,
                program_args,
            }))
        }
        Some(Command::Embedded {
            file,
            target,
            output,
            entry,
        }) => Ok(ParseArgsResult::Embedded {
            file,
            target,
            output,
            entry,
        }),
        Some(Command::Evolve {
            baseline,
            candidate,
            cases,
            manifest,
            scenarios,
            test,
            min_improved_steps,
            constitution,
            constitution_sha256,
            audit,
            audit_head,
            min_output,
            max_output,
            abi,
            bound,
            require_allocation_free,
            validate,
            judging,
            audit_trust,
        }) => Ok(ParseArgsResult::Evolve {
            baseline,
            candidate,
            cases,
            manifest,
            scenarios,
            test,
            min_improved_steps,
            constitution,
            constitution_sha256,
            audit,
            audit_head,
            min_output,
            max_output,
            abi,
            bound,
            require_allocation_free,
            validate,
            judging,
            audit_trust,
        }),
        Some(Command::EvolveUnrestricted {
            candidate,
            manifest,
            acknowledge_unsafe,
        }) => Ok(ParseArgsResult::EvolveUnrestricted {
            candidate,
            manifest,
            acknowledge_unsafe,
        }),
        Some(Command::EvolveSearch {
            baseline,
            cases,
            generations,
            pop_size,
            mutation_rate,
            crossover_rate,
            tournament_size,
            elite_count,
            max_depth,
            parsimony_weight,
            target_loss,
            seed,
            out_candidate,
            promote,
            constitution,
            constitution_sha256,
            audit,
            audit_head,
            min_output,
            max_output,
            abi,
            judging,
            audit_trust,
        }) => Ok(ParseArgsResult::EvolveSearch {
            baseline,
            cases,
            generations,
            pop_size,
            mutation_rate,
            crossover_rate,
            tournament_size,
            elite_count,
            max_depth,
            parsimony_weight,
            target_loss,
            seed,
            out_candidate,
            promote,
            constitution,
            constitution_sha256,
            audit,
            audit_head,
            min_output,
            max_output,
            abi,
            judging,
            audit_trust,
        }),
        Some(Command::EvolveLive(args)) => Ok(ParseArgsResult::EvolveLive(args)),
        Some(Command::EvolveServe(args)) => Ok(ParseArgsResult::EvolveServe(args)),
        Some(Command::Meta { file, emit_ir }) => Ok(ParseArgsResult::Meta { file, emit_ir }),
        Some(Command::Repl) => Ok(ParseArgsResult::Repl),
        Some(Command::Lsp { .. }) => Ok(ParseArgsResult::Lsp),
        Some(Command::Dap { .. }) => Ok(ParseArgsResult::Dap {
            sandbox: cli.sandbox,
            strict_effects: cli.strict_effects,
        }),
        Some(Command::Pkg { args }) => Ok(ParseArgsResult::Pkg { args }),
        Some(Command::Bindgen {
            header,
            output,
            lib,
            cpp,
            include_dirs,
            defines,
            shim_out,
            no_clang,
        }) => Ok(ParseArgsResult::Bindgen {
            header,
            output,
            lib,
            cpp,
            include_dirs,
            defines,
            shim_out,
            no_clang,
        }),
        Some(Command::Bench { file, iterations }) => {
            Ok(ParseArgsResult::Bench { file, iterations })
        }
        Some(Command::Profile { file, svg, folded }) => Ok(ParseArgsResult::Profile {
            options: crate::profiler::ProfileOptions {
                file,
                svg,
                folded,
                max_steps: if steps_given { cli.max_steps } else { 0 },
                max_depth: cli.max_depth,
            },
            program_args: cli.program_args,
            error_format: cli.error_format,
        }),
        Some(Command::Test {
            file,
            filter,
            exact,
            no_color,
        }) => Ok(ParseArgsResult::Test {
            file,
            filter,
            exact,
            no_color,
        }),
        Some(Command::Explain { code }) => Ok(ParseArgsResult::Explain(code)),
        Some(Command::Upgrade {
            check,
            yes,
            force,
            full,
        }) => Ok(ParseArgsResult::Upgrade {
            check,
            yes,
            force,
            full,
        }),
        Some(Command::Setup {
            components,
            dir,
            yes,
            force,
        }) => Ok(ParseArgsResult::Setup {
            components,
            dir,
            yes,
            force,
        }),
        Some(Command::Check { paths }) => Ok(ParseArgsResult::Check {
            paths: if paths.is_empty() {
                cli.file.into_iter().collect()
            } else {
                paths
            },
            json: matches!(cli.error_format, ErrorFormatCli::Json),
        }),
        Some(Command::Watch { file, test, check }) => {
            Ok(ParseArgsResult::Watch { file, test, check })
        }
        Some(Command::Doctor { fix }) => Ok(ParseArgsResult::Doctor { fix }),
        Some(Command::New { template, name }) => Ok(ParseArgsResult::New { template, name }),
        Some(Command::BugReport { file, output, run }) => {
            Ok(ParseArgsResult::BugReport { file, output, run })
        }
        Some(Command::Install { url }) => Ok(ParseArgsResult::Install { url }),
        Some(Command::Fmt { file, check }) => Ok(ParseArgsResult::Fmt { file, check }),
        Some(Command::Docs { file, output }) => Ok(ParseArgsResult::Docs { file, output }),
        Some(Command::Completions { shell }) => Ok(ParseArgsResult::Completions(shell.into())),
        Some(Command::ServiceDaemon {
            upstream,
            listen,
            ticks,
            tick_ms,
            max_inflight,
            target_p99,
            error_budget,
            headless,
            audit,
            serve,
            port,
            tls_cert,
            tls_key,
            tls_client_ca,
            upstream_ca,
            cache_ttl_ms,
        }) => Ok(ParseArgsResult::ServiceDaemon {
            upstream,
            listen,
            ticks,
            tick_ms,
            max_inflight,
            target_p99,
            error_budget,
            headless,
            audit,
            serve,
            port,
            tls_cert,
            tls_key,
            tls_client_ca,
            upstream_ca,
            cache_ttl_ms,
        }),
        None => {
            // No subcommand — treat as direct compilation request
            let path = cli
                .file
                .ok_or_else(|| "no input file specified".to_owned())?;
            Ok(ParseArgsResult::Args(CliArgs {
                path,
                emit: cli.emit.into(),
                output: cli.output,
                run_after_build: false,
                target: cli.target,
                dump_ir_after: cli.dump_ir_after,
                max_steps: cli.max_steps,
                max_depth: cli.max_depth,
                no_cache: cli.no_cache,
                sandbox: cli.sandbox,
                strict_effects: cli.strict_effects,
                strict_ownership: cli.strict_ownership,
                simd: cli.simd,
                pgo_generate: cli.pgo_generate,
                pgo_use: cli.pgo_use.clone(),
                weights: cli.weights.clone(),
                gpu: cli.gpu.clone(),
                error_format: cli.error_format,
                debug: cli.debug,
                gui_subsystem: false,
                shared_lib: false,
                program_args: cli.program_args.clone(),
            }))
        }
    }
}

/// Returns the version string for the CLI (GCC-style verbose output).
pub fn version_text() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let build_date = option_env!("IRIS_BUILD_DATE").unwrap_or("unknown");
    let target = option_env!("IRIS_TARGET").unwrap_or("unknown");
    let host = option_env!("IRIS_HOST").unwrap_or("unknown");
    let profile = option_env!("IRIS_PROFILE").unwrap_or("unknown");
    let opt_level = option_env!("IRIS_OPT_LEVEL").unwrap_or("unknown");
    let git_hash = option_env!("IRIS_GIT_HASH").unwrap_or("unknown");
    let git_hash_short = option_env!("IRIS_GIT_HASH_SHORT").unwrap_or("unknown");
    let git_branch = option_env!("IRIS_GIT_BRANCH").unwrap_or("unknown");
    let git_dirty = option_env!("IRIS_GIT_DIRTY").unwrap_or("false");
    let rustc_ver = option_env!("IRIS_RUSTC_VERSION").unwrap_or("unknown");

    // Detect thread model.
    let thread_model = if cfg!(target_family = "windows") {
        "win32"
    } else {
        "posix"
    };

    let dirty_flag = if git_dirty == "true" {
        " (modified)"
    } else {
        ""
    };

    format!(
        "iris {version} ({git_hash_short} {build_date}){dirty}\n\
         IRIS — Intermediate Representation for Intelligent Systems\n\
         Copyright (C) 2024-2026 Moon & IRIS Project Contributors\n\
         License: Apache-2.0 <https://www.apache.org/licenses/LICENSE-2.0>\n\
         Licensed under the Apache License, Version 2.0.\n\
         There is NO WARRANTY, to the extent permitted by law.\n\
         \n\
         Compiler:\n\
           Version:       {version}\n\
           Git commit:    {git_hash}\n\
           Git branch:    {git_branch}\n\
           Build date:    {build_date}\n\
         \n\
         Platform:\n\
           Target:        {target}\n\
           Host:          {host}\n\
           Thread model:  {thread_model}\n\
         \n\
         Build:\n\
           Profile:       {profile}\n\
           Opt level:     {opt_level}\n\
           Rust edition:  2021\n\
           Built with:    {rustc_ver}\n",
        version = version,
        git_hash_short = git_hash_short,
        git_hash = git_hash,
        git_branch = git_branch,
        build_date = build_date,
        dirty = dirty_flag,
        target = target,
        host = host,
        profile = profile,
        opt_level = opt_level,
        thread_model = thread_model,
        rustc_ver = rustc_ver,
    )
}

/// The overview `iris --help` prints, generated from the command definitions
/// above so it cannot fall out of date (it used to be a hand-written copy that
/// lacked `evolve-live` and `evolve-serve`).
pub fn help_text() -> String {
    let mut cmd = Cli::command()
        .about("IRIS compiler: build, run, test and check IRIS programs")
        .after_help(
            "Examples:\n  \
             iris new app hello         start a project (templates: app, cli, server, ros2, controller, ui)\n  \
             iris run main.iris         build and run\n  \
             iris build --gui main.iris build a GUI desktop executable\n  \
             iris bundle --install      package and install a standalone UI application\n  \
             iris test                  run the test_ functions in this directory\n  \
             iris check                 find errors without building\n  \
             iris watch main.iris       run again on every save\n  \
             iris doctor                check the toolchain\n  \
             iris explain E0109         what an error code means\n\n\
             `iris <command> --help` shows a command's options.",
        );
    cmd.render_help().to_string()
}
