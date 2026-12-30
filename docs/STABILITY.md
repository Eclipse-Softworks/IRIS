# IRIS Stability Policy

> **IRIS 1.1.0-rc8 is a release candidate.** The version comes from
> [Cargo.toml](../Cargo.toml). See [known issues](known-issues.md) for open
> limitations and [the original language lock](history/current-language-lock.md)
> for the 1.0.0-rc1 baseline.

The [RC6 verification guide](rc6-verification.md) describes how to test the current candidate and distinguish native execution from cross-compilation.

This document defines the stability guarantees, deprecation process, and
versioning discipline for release candidates and stable releases.

---

## Versioning Scheme

IRIS follows [Semantic Versioning 2.0.0](https://semver.org/):

```
MAJOR.MINOR.PATCH
```

| Segment | When to bump |
| --------- | -------------- |
| **MAJOR** | Breaking changes to syntax, semantics, IR, or stdlib public API |
| **MINOR** | New features, new builtins, new passes — fully backward-compatible |
| **PATCH** | Bug fixes, performance improvements, documentation updates |

### Release-candidate rules

- A later candidate may correct syntax or semantics
  when required for safety or correctness.
- Every breaking correction must be called out in `CHANGELOG.md` with a
  migration note.
- The compatibility promise applies to stable releases.

## Final stabilization

**The feature freeze took effect on 18 December 2026 at 1.1.0-rc6.**
It applies to every language tier through the 1.1 stable release. Defer new
syntax, operators, types, language semantics, builtins, public standard
library APIs and compiler options. Keep ownership checks universal.

Prioritize incorrect compilation, crashes, memory management, concurrency,
inconsistent diagnostics, backend differences, performance regressions and
installation failures. Tests, documentation, release checks and internal
repairs can proceed. Record the failure and add a regression test for each
fix. If a necessary correctness fix changes previously accepted programs,
document the old and new behavior, rationale and migration in the changelog
and review the compatibility impact before changing a baseline.

### Exception for thirteen library modules (2026-12-25)

The project owner decided to extend `std.ais`, `std.evolve`, `std.kv`, `std.meta`,
`std.meta_learning`, `std.ml`, `std.nn`, `std.reflect`, `std.rl`, `std.ros2`,
`std.serial`, `std.tensor` and `std.uncertainty` before the stable release. New public
functions and records are allowed in these modules only. Existing functions keep their
names and signatures. The freeze still holds for the language, the builtins, the compiler
options and every other module. The release waits until the additions have passed the
same checks as the rest.

### Second exception (2026-12-25)

The project owner also decided to extend `std.ffi`, to add `std.telemetry`, and to shorten
the time from starting a program to its first output. With them came the builtins
`ffi_has`, `ffi_call_cell` and `clock_us`, and `ui_native_camera_timing` in `std.ui_protocol`.
One correction changes results: an `f64` or `f32` argument of `ffi_call_*` and `rust_call_*`
now reaches C as a `double` or `float` ([known issue #321](known-issues.md)). Nothing else
may be added under this exception.

### Third exception (2026-12-27)

The project owner decided to add `std.bigint`, whole numbers of any size, which the
Benchmarks Game program `pidigits` needs. It is written in IRIS and changes no builtin
and no existing module.

### Fourth exception (2026-12-27)

The other programs of the Benchmarks Game read and write raw bytes, which IRIS could not
do. For them `std.buffer` has `input_bytes`, `output_bytes`, `bytes_of_text` and
`text_of_bytes`, with four internal functions behind them. Nothing that existed changed.

### Fifth exception (2026-12-29)

The maintainer ordered these additions to the library and the evolution commands:

- `evolve_judge` and `evolve_report` in `std.evolve`, with `--judge` and the options that
  belong to it on `iris evolve`, `evolve-search` and `evolve-serve`, and `--model`,
  `--trials` and `--no-result-watch` on `evolve-live`
  ([judging by the result](governed-evolution.md#judging-by-the-result));
- `delete_file`, `move_file` and `replace_file` in `std.fs`;
- `zone_minutes`, `local_datetime`, `local_now` and `format_zone` in `std.time`.

Nothing that was there changed its name or signature.

### Sixth exception (2026-12-30)

The maintainer decided to complete the type `unit`: `()` is its value and a pattern, so that
a function can give `ok(())` for `result<unit, E>`. The type existed, but its value could not be
written. `()` was a syntax error before, so no accepted program changes. The warning W0007, for a
`result` that nobody looks at, was added to the inventory with it, and so was E0133, for a `main`
that cannot start a program: an `async` one never ran, and parameters had random values.

Run the focused checks from the repository root.

```sh
cargo test --locked -p iris --test language_freeze --test stdlib_api --test diagnostic_quality --test ownership_lifetimes --test strict_record_ownership --test transactional_effects --test pkg_registry --test upgrade_logic
```

The [RC6 inventory](rc6-language.txt) records the lexer's reserved words and
literals, punctuation tokens up to three characters, built-in completion
names, registered effects, explained diagnostic codes, and the main options
for `iris`, `iris run` and `iris build`. It pins the normalized digest of the
[standard library signatures](stdlib-api.txt). The two tests compare live
compiler data with these files. On a mismatch inspect the proposed output
in `target/rc6-language.next.txt` or `target/stdlib-api.next.txt`. Keep the
reviewed files unchanged when the difference is a regression.

The inventory cannot detect every grammar or behavior change. Word probes
use candidates from the lexer source. Contextual syntax, builtins outside
the registries, diagnostic locations and execution results still require
review and behavioral tests. Run the [candidate checks](#candidate-verification)
and [platform checks](rc6-verification.md) on the proposed release revision.
Track remaining evidence against the [stable promotion criteria](#evidence-for-stable-promotion).
Passing the freeze checks alone does not promote a candidate.

## Stable release rules

- **All breaking changes require a MAJOR bump.**
- Deprecated features survive for at least **two MINOR releases** before removal.
- The compiler emits deprecation warnings with actionable migration advice.

---

## Stability Tiers

Every language feature and API surface is categorized into one of three tiers:

### Tier 1 — Compatibility target

These features form the compatibility target. Each candidate needs test
evidence for the features and platforms it claims to support.

- Core syntax: `def`, inferred `val`/`var`, `if/else`, `while`, `for`, `when`
- Scalar types: `i32`, `i64`, `f32`, `f64`, `bool`, `str`
- Records (`record`) and enums (`choice`)
- `option<T>` and `result<T,E>` with `?` operator
- Pattern matching (`when`)
- Standard builtins: `print`, `len`, `concat`, `to_str`, etc.
- CLI: `iris run`, `iris build`, `iris repl`
- ML built-ins: `tensor<T,[dims]>`, `einsum`, `grad<T>`, `sparse<T>`
- Model DSL (`model { ... }`)
- ONNX codegen (text graph)
- DAP debugger protocol
- `atomic<T>`, `mutex<T>`

### Tier 2 — Provisional

These features are fully implemented and tested but may see refinement in
syntax or semantics before stabilization.

- Generics and traits (`trait`, `impl`)
- Closures and higher-order functions
- Concurrency primitives: `channel<T>`, `spawn`, `par for`, `async/await`
- Collections: `list<T>`, `map<K,V>`, deque, heap, queue, bitset
- FFI: C, Python, Rust
- Standard library modules listed in the [embedded registry](../src/stdlib/mod.rs)
- Package manager (`iris pkg`), including `publish`, `search` and `serve` (added 2026-10-21)
- `--simd`, `--pgo-generate`/`--pgo-use`, binary ONNX with `--weights`, and
  `--emit python-ext` (rewritten 2026-10-21, see known issues #121-#128)

### Tier 3 — Experimental

These features are available but subject to redesign or removal.

- Obscure/undocumented CLI flags
- Custom compiler passes API
- `--gpu cuda` and `--emit cuda`/`cuda-ptx`: device code tested on the CPU,
  not yet run on an NVIDIA GPU (known issue #124)
- `--emit tensorrt`: not yet run where TensorRT is installed (#129)

---

## Deprecation Process

1. **Announce** — The feature is marked deprecated in `CHANGELOG.md` and the
   compiler emits a warning: `warning[D001]: 'old_name' is deprecated, use
   'new_name' instead (will be removed in 0.X)`.
2. **Grace period** — The deprecated feature continues to work for at least
   two minor releases for stable versions or one minor release for candidates.
3. **Remove** — The feature is removed. The compiler emits a hard error with a
   migration hint pointing to the replacement.

---

## Candidate verification

Run the [release workflow](../.github/workflows/release.yml) checks from the
repository root with a Rust toolchain, a C compiler and the native linker available.

```sh
cargo check --locked --all-targets
cargo test --locked --lib --test iris_corpus --test assert_location --test differential
cargo test --locked --test diagnostic_quality --test runtime_errors --test stdlib_coverage --test stdlib_text_contracts --test stdlib_strict_effects
cargo test --locked --test native_sandbox_security
cargo test --locked --test ros2_live ros2_live_stdlib_contract -- --nocapture
```

The corpus runs positive examples natively. For portable examples both native
and interpreted runs must succeed and agree on stdout. The native-only
`test_adaptive.iris` is listed separately. Negative examples must fail with
their expected diagnostic. Generated programs exercise combinations of
features. Runtime tests compare the diagnostic code, source location and
expected message on both backends. Standard library checks exercise text
operations and flag new public functions without an asserting caller.
Every registered module must compile under strict effects without unused
effect warnings. Negative fixtures check that missing effects still fail.
The ROS 2 contract needs a loadable bridge and a sourced ROS 2 installation.
Check the test output for a skip on hosts without those dependencies.

The tag must equal `v` followed by the manifest version. The workflow runs
these checks on Linux before creating a GitHub release. Prerelease tags
produce prereleases. Since 1.1.0-rc7 they also go to Homebrew, Scoop and the
extension stores, and only the APT and RPM repositories wait for a stable
release.

## Evidence for stable promotion

Review these criteria against the exact revision being promoted. Record links
to the results, platform and outstanding failures in the release notes.
The automated candidate checks cover only part of this review.

| Area | Evidence to review |
| --- | --- |
| Tier 1 | Fuzz results for the lexer, parser, lowerer and compiler |
| Test coverage | Module coverage across `src/`, at least 200 unit tests and 1,000 integration tests |
| Language contract | Published specification and changelog from 0.1.0 through this revision, including migration notes |
| Performance | Benchmark comparisons against a recorded baseline and working regression alerts |
| C runtime | Sort complexity review, sanitizer and runtime stress results |
| Platforms | CI and installed binary checks for x86_64 and ARM64 on Linux, Windows and macOS |
| Distribution | Published VS Code extension and a verified third-party package registry |
| Security | FFI and filesystem audit findings and their resolution |
| Review | Contributions or reviews from at least three external participants |

---

## Stable release compatibility promise

> **Any valid IRIS program that compiles and runs correctly under version X.Y.Z
> will continue to compile and produce identical output under any version X.*.* 
> (same major version), unless it relies on features in Tier 3 (Experimental).**

This means:
- **Syntax** — No keywords removed or repurposed without a major bump.
- **Semantics** — No silent changes to runtime behavior.
- **Builtins** — No builtins removed; signatures are frozen.
- **CLI** — `iris run` and `iris build` flags are stable.
- **IR format** — The textual IR format is informational, not stable. The binary
  IR cache format may change between minor versions (caches are invalidated
  automatically).

---

## Reporting Breakage

If you believe a release introduced an unintentional breaking change:

1. Open a GitHub issue with the tag `breaking-change`.
2. Include the IRIS version, platform, minimal reproducing `.iris` file, and
   expected vs. actual behavior.
3. The maintainers will triage within 48 hours and issue a patch release if the
   breakage is confirmed unintentional.

---

*This policy is versioned alongside the project. Updated 2026-12-18.*
