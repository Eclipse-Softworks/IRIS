# IRIS compiler fuzzing

On x64 Windows with stable Rust for MSVC, the MSVC build tools and LLVM's
`clang`, `lld-link` and compiler runtime libraries, run this from the checkout.

```powershell
./scripts/fuzz_compiler_windows.ps1 -Runs 20000 -Seed 6107
```

The script builds a separate copy of the IRIS library with LLVM coverage
instrumentation. It links the four targets to libFuzzer and runs the compiler
twice with distinct seeds under the same ownership rules. The run budget applies to each of the
five invocations. The supplied command requests 100,000 executions in total.
The Windows driver uses the same target functions as the nightly
`cargo fuzz` entry points. It requires the x64 libFuzzer and standalone UBSan
archives. The latter supplies the Windows coverage section boundaries.
This is coverage instrumentation. The separate runtime fixture uses
AddressSanitizer.

The lexer and parser accept arbitrary byte buffers and skip invalid UTF-8.
The lowerer also handles partially recovered syntax trees. The compiler runs
parser recovery and sends clean parses through the module pipeline, including
borrow checking, drop elaboration and IR printing. The targets never execute
programs from the corpus. A diagnostic for invalid source is an expected result.

The first corpus directory is writable and belongs to the current run.
The versioned `fuzz/corpus` directory supplies seeds. Look under
`target/rc4-fuzz/run-<seed>-<pid>/<stage>/` for each log, generated inputs
and any failure artifacts. Check the final execution count and nonzero
coverage in `run.log`. Coverage counts describe instrumented program points,
not a percentage of all compiler behavior. A fixed seed helps reproduce a run,
but compiler versions, scheduling and the initial corpus can affect mutations.
