//! Performance benchmarking framework for IRIS programs.
//!
//! `iris bench <file.iris>` compiles and executes a file multiple times,
//! reporting statistics: min, max, mean, median, and standard deviation.

use std::path::Path;
use std::time::Instant;

use crate::codegen::build::EvalProgram;

/// Number of warm-up iterations before measurement.
const WARMUP_ITERS: usize = 3;
/// Default number of measured iterations.
pub(crate) const DEFAULT_ITERS: usize = 10;

/// Single benchmark result for one iteration.
#[derive(Debug, Clone)]
struct Sample {
    /// Parse time in microseconds.
    parse_us: u64,
    /// Lower + pass pipeline time in microseconds.
    compile_us: u64,
    /// Time to write the native code and link it, in microseconds.
    build_us: u64,
    /// Time of the program itself, from its start to its end, in microseconds.
    run_us: u64,
    /// Total wall-clock time in microseconds.
    total_us: u64,
}

/// Aggregated statistics.
#[derive(Debug)]
struct Stats {
    min: f64,
    max: f64,
    mean: f64,
    median: f64,
    std_dev: f64,
}

fn compute_stats(values: &[f64]) -> Stats {
    let n = values.len() as f64;
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let min = sorted[0];
    let max = *sorted.last().expect("values is non-empty");
    let mean = sorted.iter().sum::<f64>() / n;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
    } else {
        sorted[sorted.len() / 2]
    };
    let variance = sorted.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
    let std_dev = variance.sqrt();
    Stats {
        min,
        max,
        mean,
        median,
        std_dev,
    }
}

fn format_us(us: f64) -> String {
    if us >= 1_000_000.0 {
        format!("{:.3}s", us / 1_000_000.0)
    } else if us >= 1_000.0 {
        format!("{:.3}ms", us / 1_000.0)
    } else {
        format!("{:.1}µs", us)
    }
}

/// Run a benchmark for a single IRIS file.
fn bench_file(path: &Path, iterations: usize) -> Result<(), String> {
    let source = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let failed = |error: crate::Error| {
        let shown = crate::diagnostics::render_error_with_file(
            &source,
            &error,
            &path.display().to_string(),
        );
        format!("benchmark failed\n{}", shown.trim_end())
    };

    eprintln!("\x1b[1;36mBenchmarking\x1b[0m {}", path.display());
    eprintln!(
        "  {} warm-up iterations, {} measured iterations\n",
        WARMUP_ITERS, iterations
    );

    // Warm-up
    let mut program = None;
    for _ in 0..WARMUP_ITERS {
        run_single(path, &mut program).map_err(failed)?;
    }

    // Measured iterations
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        samples.push(run_single(path, &mut program).map_err(failed)?);
    }

    // Report
    let stats = |time: fn(&Sample) -> u64| {
        compute_stats(&samples.iter().map(|s| time(s) as f64).collect::<Vec<_>>())
    };
    let run = stats(|s| s.run_us);
    eprintln!(
        "  \x1b[1mPhase          Min          Mean         Median       Max          StdDev\x1b[0m"
    );
    for (name, phase) in [
        ("Parse", &stats(|s| s.parse_us)),
        ("Compile", &stats(|s| s.compile_us)),
        ("Build", &stats(|s| s.build_us)),
        ("Run", &run),
        ("Total", &stats(|s| s.total_us)),
    ] {
        let line = format!(
            "{:<14} {:<12} {:<12} {:<12} {:<12} {}",
            name,
            format_us(phase.min),
            format_us(phase.mean),
            format_us(phase.median),
            format_us(phase.max),
            format_us(phase.std_dev)
        );
        match name {
            "Total" => eprintln!("  \x1b[1m{line}\x1b[0m"),
            _ => eprintln!("  {line}"),
        }
    }

    eprintln!(
        "\n  throughput: \x1b[1;32m{:.1}\x1b[0m runs/sec",
        1_000_000.0 / run.mean.max(1.0)
    );

    Ok(())
}

/// One full iteration: parse the file and what it brings, compile to IR,
/// build the native program and run it. What runs is the first program built,
/// kept in `program`: the system's virus scanner looks at a new program before
/// its first start, which can take far longer than the program.
fn run_single(path: &Path, program: &mut Option<EvalProgram>) -> Result<Sample, crate::Error> {
    let started = Instant::now();
    let mut files = crate::compiler::FileCompiler::new();
    // Every iteration does the same work.
    files.disable_cache();
    let mut ast = files.compile_file_to_ast(path, &[])?;
    let parse = started.elapsed();

    let module_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("bench");
    let compile_started = Instant::now();
    let ir = crate::compile_ast_to_module(&mut ast, module_name, None)?;
    let compile = compile_started.elapsed();

    let (build, run) = if crate::codegen::build::force_interpreter() {
        let run_started = Instant::now();
        crate::eval_ir_module(&ir)?;
        (std::time::Duration::ZERO, run_started.elapsed())
    } else {
        crate::security::validate_module_ffi(&ir.extern_fns)
            .map_err(|e| crate::Error::Interp(crate::error::InterpError::SecurityViolation(e)))?;
        let build_started = Instant::now();
        let built = EvalProgram::build(&ir)?;
        let build = build_started.elapsed();
        (build, program.get_or_insert(built).run(&ir)?)
    };

    Ok(Sample {
        parse_us: parse.as_micros() as u64,
        compile_us: compile.as_micros() as u64,
        build_us: build.as_micros() as u64,
        run_us: run.as_micros() as u64,
        total_us: (parse + compile + build + run).as_micros() as u64,
    })
}

// ---------------------------------------------------------------------------
// CLI dispatcher
// ---------------------------------------------------------------------------

/// Run a benchmark after clap has validated the command-line arguments.
pub fn run_bench_command(file: &Path, iterations: usize) -> Result<(), String> {
    if iterations == 0 {
        return Err("--iterations must be greater than zero".to_owned());
    }
    if !file.exists() {
        return Err(format!("file not found: {}", file.display()));
    }

    bench_file(file, iterations)
}
