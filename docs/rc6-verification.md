# Verifying IRIS 1.1.0-rc6

This procedure builds a local, unsigned candidate. It does not create a tag,
publish a release or update package feeds. Use a fresh directory when
installing a candidate alongside an older compiler.

## Final stabilization checklist

The [feature freeze](STABILITY.md#final-stabilization) began on 18 December
2026. Keep the 1.1.0-rc6 candidate available as a comparison build. For any
replacement candidate, record the source revision, platform, tool versions,
test results and archive hashes together.

| Area | Evidence and remaining work |
| --- | --- |
| Compatibility | Run the [focused tests](STABILITY.md#final-stabilization) for each fix. Compare the [language inventory](rc6-language.txt) and [standard library signatures](stdlib-api.txt). Check behavior with the positive, negative and backend comparison suites. |
| Correctness and memory | Preserve lifetime and transaction regressions. Repeat the full suite, sanitizer checks and concurrent soak on the revision proposed for promotion. Record coverage and compiler stress results for that revision. |
| Performance | Run `python .github/scripts/test_benchmarks.py`. The first successful CI benchmark collection after the timing-unit fix establishes a fresh baseline. Review later measurements against that baseline and investigate regressions. |
| Platforms | Obtain native installed-compiler results for Windows, Linux and macOS on x64 and ARM64. Identify emulated, cross-compiled and skipped checks separately. Verify the hosted native and installer jobs. |
| Documentation | The initial RC6 Rust documentation build reported nine unresolved links, five links to private items and sixteen unclosed tags. On 19 December 2026, `cargo doc --locked --workspace --no-deps` reported no warnings, and the same build with `RUSTDOCFLAGS='-D warnings'` succeeded for all seven crates. Repeat it before regenerating the API documentation. |
| Promotion | Review the [remaining promotion criteria](STABILITY.md#evidence-for-stable-promotion), including independent reviews, distribution and audit evidence. Record signing status before any release decision. |

The [stabilization review](rc6-stabilization.md) records the results for the candidate of 25 December, those of 24 December and the remaining platform checks.

## Build and test

Run these commands from the repository root on Windows x64 with Rust, LLVM,
MinGW UCRT64 and Python 3.11 or newer. The checks use the locked dependencies.
When the Cargo cache is populated, add --offline to the Cargo commands.

    $env:IRIS_GENERATE_PREBUILT = '1'
    cargo build --locked --release -p iris -p iris_ui_host -p iris_net_tls -p iris_ffi -p iris_evolve_host
    .\target\release\iris.exe --version
    cargo fmt --all -- --check
    cargo check --locked --workspace --all-targets
    cargo clippy --locked -p iris --all-targets -- -D warnings
    cargo test --locked --workspace --no-fail-fast
    cargo test --locked --workspace --doc
    cargo check --locked --manifest-path fuzz/Cargo.toml --bins
    python scripts/check_portability.py target/release/iris.exe --objects
    .\scripts\check_runtime_memory.ps1
    python scripts/check_native_runtime.py --cycles 25000 --samples 7
    $env:IRIS_EVOLUTION_LIB = (Resolve-Path target/release/iris_evolution.dll).Path
    python -m unittest discover -s bindings/python/tests

The workspace suite can also be executed by building all test executables
with cargo test --workspace --no-run --message-format=json-render-diagnostics
and running each one from its package directory. Supply CARGO_MANIFEST_DIR,
CARGO_BIN_EXE_iris and the same runtime dependencies to each process. Compare
the completed executable list against the build manifest. Count ignored
tests separately. Doctests require their own command in this mode.

Models in ONNX Runtime, TensorFlow and LibTorch are tested by
`cargo test --test ml_libraries -- --ignored`, where a missing library is a failure.
See [ML backends](ml-backends.md#testing-with-the-real-libraries). The caller inventory
and the [API snapshot](stdlib-api.txt) provide different checks. Neither
establishes correct behavior for all inputs.

## Windows archives and upgrades

    python installer/windows/package_candidate.py
    python installer/windows/package_candidate.py --toolchain PATH_TO_STAGED_TOOLCHAIN
    .\installer\tests\download.ps1 -Compiler target\release\iris.exe
    bash installer/tests/download.sh
    python installer/tests/installed_cli.py dist/IRIS-1.1.0-rc6-windows-x64-lightweight.zip --version 1.1.0-rc6 --previous OLD_COMPILER
    python installer/tests/installed_cli.py dist/IRIS-1.1.0-rc6-windows-x64-bundled.zip --version 1.1.0-rc6 --previous OLD_COMPILER --bundled

Use the version in LLVM_VERSION. The staged tree has llvm/bin, LLVM resource
headers, ucrt64/include, ucrt64/lib with GCC support files, and licenses
including LLVM-LICENSE.txt. The lightweight package requires host tools.
The bundled package check strips PATH for doctor, standalone compilation and
execution, and verifies which compiler, linker and headers doctor selected.
This still runs on a configured Windows host with its system DLLs.
Both archive tests use temporary prefixes and compare the installed compiler
and IRIS DLLs against the archive. The installer tests simulate a locked
executable after swapping the toolchain and DLLs. The rollback covers those
components. Editor settings, completions, icons and documentation are
separate steps. A process kill or power failure can still interrupt a swap.

For existing projects change an exact stats pin from 0.1.0 to 0.1.1 in
iris.toml, run iris pkg update stats, then refresh any vendored dependencies
with iris pkg vendor. Check iris pkg run --offline --locked. Save the
updated manifest and lockfile together. Registry staging is per dependency.
An update of several packages can still complete partially.

## Platform and runtime evidence

Run the Native Smoke and Install Smoke workflows on the candidate revision.
The release job requires both. The native smoke matrix runs Linux x64 and
ARM64, Windows x64 and macOS ARM64. For a native support claim on additional
platforms, run the host smoke and installer on those systems too. Cross-target
object checks verify target triples, formats and machine types only.
The [RC5 workload guide](history/rc5-verification.md) describes the paired timing
method. For RC6 compare the previous runtime source with the new one using
the --baseline option. Keep measurements with competing jobs separate from
quiet runs.

On Linux run bash scripts/check_runtime_tsan.sh. For the local x64 VM check,
the deliberately racy control must trigger ThreadSanitizer before running the
IRIS fixture. After the control, verify zero sanitizer diagnostics, fixture
exit 0, IRIS_PORTABLE_OK, forward exit 0 and parallel exit 42. The ARM64 guest
runs those functional tests without ThreadSanitizer. Require zero retained
bytes, zero live reference-counted objects and balanced tracked allocations
in every memory report. The sanitizer and soak checks sample executions.
They cannot establish memory safety for every possible schedule.

