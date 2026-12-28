# RC5 verification guide

RC5 is a development milestone. The compiler's package version is independent of this review. An object file confirms target selection and instruction generation. It cannot establish successful linking, loader behavior or execution on that operating system.

## Compiler and runtime

Run these commands at the repository root. Replace the executable path with the host build on Windows. The object check requires a Clang installation with x86-64 and AArch64 support.

    cargo build --locked --release -p iris --bin iris
    python3 scripts/check_portability.py target/release/iris --objects
    cargo test --locked --workspace
    cargo test --locked --workspace --doc
    cargo fmt --all -- --check
    cargo clippy --locked -p iris --all-targets -- -D warnings

The portability check runs a forced interpreter evaluation and a separately built native executable. The fixture checks numeric list growth, repeated strings, borrowing and a parallel atomic counter. The optional object check verifies target triples and machine types across Linux, Windows and macOS. Repeat native execution on each supported host. The CI matrix tracks which jobs only cross-compile.

## Workload and measurement

    python3 scripts/check_native_runtime.py --cycles 25000 --samples 11
    bash scripts/check_runtime_tsan.sh

Run the ThreadSanitizer command on Linux. On Windows use PowerShell to run the separate AddressSanitizer fixture.

    .\scripts\check_runtime_memory.ps1

The soak runs successive rounds of weak-reference upgrades, worker joins, collection requests and atomic operations within one process. It requires the final cycle marker, balanced allocations, no retained bytes and zero live reference-counted objects. These counters cover the IRIS allocator. They do not measure total process memory. The timeout is configurable.

For paired benchmark results, pass --baseline followed by the path of the earlier iris_runtime.c with compatible headers. The runner compiles both versions with identical options and alternates their execution order. It reports medians and peak tracked heap under target/runtime-checks. Use an otherwise idle host for timing comparisons. The workloads measure short numeric lists, growth to 1,025 values and repetition of one-byte and three-byte strings.

## Packages and installation

Run the offline download tests with a locally built compiler. The scripts use temporary prefixes and avoid editing the user's PATH.

    bash installer/tests/download.sh
    .\installer\tests\download.ps1 -Compiler target\release\iris.exe

To check a locally assembled Windows archive with install.ps1 and bin/iris.exe, run the following with the paths of the archive and an earlier compiler.

    python installer/tests/installed_cli.py PATH_TO_ARCHIVE --previous OLD_COMPILER

The archive test checks executable identity, doctor, native compilation and an upgrade between two pinned stats versions. Version 0.1.0 moves a list inside variance_f64 before reusing it and cannot compile under universal ownership. Change the stats requirement in iris.toml to allow 0.1.1. Run `iris pkg update stats`, refresh vendored dependencies with `iris pkg vendor` and verify with `iris pkg run --offline --locked`. Commit the updated manifest and lockfile together. The 0.1.0 archive remains unchanged.

Executable replacement is staged separately from the installation of DLLs, tools and editor assets. Those other files are outside the executable rollback guarantee.

## Compatibility

The [language specification](../SPEC.md) describes ownership modes. The [API snapshot](../stdlib-api.txt) covers registered modules and their source declarations. The API test uses the IRIS lexer and omits ordinary function bodies. Review implementation behavior separately with the standard library and corpus suites. The lexical caller inventory alone does not demonstrate that every input, result or backend was tested.
