# IRIS 1.1.0-rc6 stabilization review, 24 and 25 December 2026

The results below belong to the candidates of 24 and 25 December. The source has changed since, and later changes are not covered by them. Files under `dist/` are local builds and are not part of the repository.

This is a local, unsigned candidate. Stable promotion remains on hold. The [verification guide](rc6-verification.md) and [promotion criteria](STABILITY.md#evidence-for-stable-promotion) still apply.

## 25 December: current candidate

This candidate replaces the one of 24 December. Its compiler has SHA-256 `147c80b503de313f81f83ebd0649e1e62ea64977164da3c6b7081e23f255d8f9`. The full test run, the release build and every check below used the same source, listed in the [source inventory](../dist/rc6-20261225/candidate-source.json). Afterwards only this review and the verification guide changed. The sections after this one describe the candidate of 24 December.

| Check | Result |
| --- | --- |
| Workspace tests | One complete run with a test build of the compiler: 282 test programs, 2,528 passed, 0 failed, 4 ignored. See the [result of each program](../dist/rc6-20261225/workspace-results.csv). Three of the ignored tests are entry points for sandbox workers. The fourth downloads the public release. |
| Formatting, lints and documentation tests | `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace --doc` passed. |
| Fuzzing | The standard script passed: 5,000 inputs for each of five stages. Five longer runs of three minutes then tried 2,227,819 inputs on the parser, the lowerer and the whole compiler. There was no crash, no timeout and no input above the memory limit. The lexer had only the 5,000 inputs. Fuzzing compiles programs and never runs them. |
| Memory | AddressSanitizer passed on the Windows runtime, and its deliberate errors were detected. The [soak](../dist/rc6-20261225/native-memory.json) ran 25,000 cycles with 571,589,200 allocations and as many frees, and retained nothing. |
| Windows x64 packages | The [bundled](../dist/rc6-20261225/IRIS-1.1.0-rc6-windows-x64-bundled.zip) and [lightweight](../dist/rc6-20261225/IRIS-1.1.0-rc6-windows-x64-lightweight.zip) packages installed over the compiler of 24 December in temporary folders. Both then passed the interpreter, standalone build and package upgrade checks. The download scripts passed their rollback tests, and the five Python binding tests passed. |
| Portability | The [host report](../dist/rc6-20261225/portability-verified.json) covers Windows 11 x64. Object files for Linux, macOS and Windows on x64 and ARM64 have the right format. **They were not run.** |
| Benchmarks | All 13 programs gave the same output as before. Median times moved between 5.2% faster and 2.3% slower than the compiler of 24 December. Each run takes about 7 ms, most of it process startup, so this shows no slowdown and no improvement. See the [measurements](../dist/rc6-20261225/native-benchmarks.json). |

**Changes since 24 December.** Known issues #271 to #310 describe the fixes, and the [changelog](CHANGELOG.md#library-corrections-that-change-results-2026-12-25) says which results change. Thirteen library modules gained features under [an exception to the freeze](STABILITY.md#exception-for-thirteen-library-modules-2026-12-25). Translating 384 programs of the repository to intermediate code took 96 seconds instead of 230, and the peak memory fell from 1,977 MB to 337 MB (known issue #308). Both compilers were test builds. The intermediate code was the same, apart from the order of some functions, which used to vary between builds (#309).

**Not verified for this candidate:**

- Nothing has run on Linux or macOS. The Rust code type-checks for x64 Linux and ARM64 macOS, and the C runtime compiles for both. No package was built for them.
- ThreadSanitizer and AddressSanitizer have not run on Linux with this source.
- The coverage checks did not require the ONNX, TensorFlow and LibTorch libraries.
- `std.serial` and `std.ros2` have not controlled real hardware ([known issue #74](known-issues.md)).
- The type agreement figures under "Source and type checking" were not measured again.
- Nobody outside the project has reviewed or tested it. It is unsigned and unpublished.

Hold the stable release until the remaining [promotion criteria](STABILITY.md#evidence-for-stable-promotion) are met.

The [tester package](../dist/rc6-20261225/IRIS-rc6-windows-x64-tester.zip) contains both Windows packages, their checksums, the review kit and [instructions](../dist/rc6-20261225/tester-instructions.md).

## Test results

| Check | Result |
| --- | --- |
| Original workspace manifest | All 268 executables accounted for against the refreshed runtime. The first run recorded 2,440 passed, 14 failed and four ignored. The 14 failures came from ten suites. |
| Reruns | All ten affected suites passed after corrections. The [combined record](../dist/rc6-20261224/workspace-results.csv) has 2,455 passed, zero failed and four ignored. It uses revised results for 15 suites, including a new library test, and original results for 253. A complete run on the final compiler snapshot remains a promotion check. |
| Additional checks | Two tests outside that original manifest passed. One evaluated 24 generated programs against an independent evaluator. The other checked six entry point cases on both backends. The revised language suite passed 955 cases. The workspace doctest ran successfully. Cargo skips documentation tests for unsupported dynamic-library targets. |
| Windows x64 | Both [bundled](../dist/rc6-20261224/IRIS-1.1.0-rc6-windows-x64-bundled.zip) and [lightweight](../dist/rc6-20261224/IRIS-1.1.0-rc6-windows-x64-lightweight.zip) installations replaced the prior compiler in temporary prefixes. Both passed interpreter, standalone build, execution and package upgrade checks. The bundled test restricted PATH and checked tool selection. The five Python binding tests and the offline installer rollback tests passed. |
| Portability | The [host report](../dist/rc6-20261224/portability-verified.json) records the final compiler digest and Windows 11 x64 execution. Object headers and target triples passed on x64 and ARM64 for Linux, macOS and Windows. Native installations on the other five hosts remain unverified. |
| Native benchmarks | All 13 programs matched output. Across ten alternating launches per compiler after warmup, median changes ranged from 5.5% faster to 5.9% slower relative to the 23 December executable. No program exceeded the local 50% alert threshold. These short tests include process startup. No throughput improvement is claimed. See the [raw measurements](../dist/rc6-20261224/native-benchmarks.json). |

The initial execution used a Cargo test manifest, with two queues for independent suites. One overlapping suite was counted once. The first run included the latest runtime. Another Cargo job replaced the debug CLI during that run. The [initial inventory](../dist/rc6-20261224/history/snapshot.json) and [updated test inputs](../dist/rc6-20261224/history/test-input-updates.json) are retained. The four ignored tests consist of three sandbox worker entry points and the public release download test. The local review did not download a public release.

Nine failing suites involved Windows linker or worker startup. The runner cleared `IRIS_LD`. The compiler then missed the PATH installation of `ld.lld`, and the fallback could depend on a DLL the sandbox cannot load. The corrected compiler passed the affected tests with the override still absent. One isolated rerun needed the companion DLLs built in that same directory. The remaining initial failure was an Arduino Uno fixture that could lose its loop to optimization. It now tests cyclic control flow and fixed arrays independently.

The first compile-and-evaluate timing pilot on one build varied from 0.7 to 17 seconds for the same input. It was stopped before comparison. The native comparison builds once per version, measures execution separately and records the individual samples. Reproduce it with `python scripts/compare_native_benches.py OLD_COMPILER NEW_COMPILER report.json`. The compile-and-evaluate CI baseline still needs its own run on a controlled host.

## Candidate boundary

The [Windows tester ZIP](../dist/rc6-20261224/IRIS-rc6-windows-x64-tester.zip) includes both packages, checksums, an offline smoke test and review instructions. The release binary SHA-256 is `cc8ac6e2c3ce00f554b99d3495d43a594b028ee351882fc2ddd09236ab8d4d10`. The candidate passed formatting checks. The live workspace passed `cargo check --locked --workspace --all-targets -j 4` after additional work in `src/lower/mod.rs`, `src/lower/patterns.rs`, `src/lower/rebound.rs` and `src/pass/owned_drops.rs`. Those compiler edits are outside the tested release snapshot. The packaging script also gained a bounded retry for a temporary Windows file lock. See the [live differences](../dist/rc6-20261224/live-differences.json).

No publication, signing or external distribution took place. Hold promotion pending review of the later ownership and pattern changes, a single full run on the chosen revision, native installer and sanitizer evidence on the other hosts, a controlled compiler benchmark comparison and independent feedback.

## Source and type checking

The [evidence directory](../dist/rc6-20261224/) contains the [revised source inventory](../dist/rc6-20261224/candidate-source.json) and a [row for every initial disagreement](../dist/rc6-20261224/type-disagreements.csv). The workspace has no Git revision. The SHA-256 of the inventory is `2511b9d8c45b00323103d6d13718f100bd62587d269fbf8bf86a397000b13358`. Keep this inventory and the compiler digest with any review.

A before-and-after check of 361 input files produced 356 checker summaries, with 617,879 of 637,063 expressions typed and no reported checker errors. The 460,747 comparisons went from 137 disagreements to 128. Another 15,094 instructions had no comparable source type. The 99.9% agreement threshold is unchanged. Use `IRIS_TYPECK=compare` and `IRIS_TYPECK_ORIGIN=1` with `iris check FILE` to inspect the first 60 mismatches in a program.

| Lowered instruction | Before | After | Finding |
| --- | ---: | ---: | --- |
| Arithmetic and concatenation | 2 | 0 | The checker propagated the reference type of the left operand into the result. Both operators now use the stored value type. |
| Cell load | 41 | 34 | A load returns the value behind a mutable reference. Explicit dereferences now use that value type. |
| Borrow | 40 | 40 | The caller lends the place as a mutable reference. The expression at that position has its underlying type. |
| Integer constant | 44 | 44 | 39 formatting arguments and five placeholder zeros for discarded guard values use the enclosing expression's position. |
| Field, tuple and list projections | 7 | 7 | Projected values use a pattern's position. |
| Built-in call | 3 | 3 | The deque removal path emits an internal `list_remove` result at the source call's position. |

The checker and lowerer use a shared starting byte to associate intermediate values with source expressions. The remaining rows have plausible explanations at that boundary. They stay in the count. Confirming each result by construction would require mapping lowered values to the exact expression and its role. Do not loosen type equality or mark every instruction of a given kind as correct.

## Compiler and runtime

- A cross-thread test exposed a separate CLI issue. A unit entry printed an extra blank line natively, and a printed or returned numeric string could be mistaken for an exit status. The interpreter and native wrapper share entry selection. The CLI checks for an integer result before deriving a status. See [the exit status regression tests](../tests/eval_status.rs).
- The operator checker shares one operand unification and diagnostic path. Both lowering paths now use the same worker capture validation after removing unused captures.
- Workers reject visible task handles from another scheduler with E0373. Create and await tasks on the worker, then send results through a channel. Opaque closure environments and dynamic objects can hide captures. Task migration remains unsupported. See [the async boundaries](known-issues.md) and [compatibility decisions](CHANGELOG.md#accepted-since-the-fixes-above-2026-12-24).
- Four Windows GNU runtime objects were regenerated with source fingerprint `ee4e501164904d37`. The Windows AddressSanitizer fixture passed the normal run, the deliberate leak control and the bytes and list overflow cases. The [native soak](../dist/rc6-20261224/native-memory.json) completed 25,000 cycles, with 571,587,309 allocations and frees, zero retained bytes and zero live reference-counted objects. The microbenchmarks used seven samples.
- The local performance gate and CI collector now parse the same Total row and reject ambiguous or invalid timings. A previous local executable supplies a comparison only. Keep the reviewed CI baseline separate.

## External verification

Use the [independent review kit](../dist/rc6-20261224/IRIS-rc6-review-kit.zip) and [instructions](../dist/rc6-20261224/independent-testing.md). Record installed results individually for Windows, macOS and Linux on x64 and ARM64. Distinguish emulation from native execution. The report records the compiler target and machine as reported by the OS. It cannot detect every translation layer. Do not count an object-file header check or a local test of the kit as an independent installation.

On Unix, also run `bash installer/tests/installed_unix.sh target/release/iris 1.1.0-rc6 tests/fixtures/portable_runtime.iris` from a matching source checkout. The Windows candidate installer checks are in [the verification guide](rc6-verification.md#windows-archives-and-upgrades).
