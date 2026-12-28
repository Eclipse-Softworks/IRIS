# Contributing to IRIS

IRIS is an open-source project, and contributions are welcome: bug reports, programs that show
a problem, documentation, tests and code. You don't need to ask before a small fix. For
something larger, please open an issue or a [discussion](https://github.com/Eclipse-Softworks/IRIS/discussions) first, so that nobody works in vain.

**Right now, while 1.1.0 becomes stable:** corrections, better errors, speed, documentation and
installation. The language and the library are [frozen](STABILITY.md#final-stabilization); ideas
for them are collected in [Discussions](https://github.com/Eclipse-Softworks/IRIS/discussions/categories/ideas).

## Your first contribution

1. Look for the label [good first issue](https://github.com/Eclipse-Softworks/IRIS/labels/good%20first%20issue)
   or [help wanted](https://github.com/Eclipse-Softworks/IRIS/labels/help%20wanted), or take something that bothered you.
   Say in the issue that you work on it.
2. Fork the repository, and get your copy:
   ```bash
   git clone https://github.com/<your-username>/IRIS.git
   cd IRIS
   git remote add upstream https://github.com/Eclipse-Softworks/IRIS.git
   git checkout -b fix/what-it-fixes
   ```
3. Make the change, with a test that fails without it.
4. Push your branch and open a pull request against `master`. A draft is fine if you want advice.

## What happens with a pull request

- **Checks:** GitHub builds and tests it on Linux, Windows and macOS. For your first pull request a
  maintainer has to start them. They take one to two hours, and **Pupil gate** sums them up.
  If something fails, Pupil says in a comment what it was. Write `@pupil why` or `@pupil retry` on your
  pull request to ask again; [all commands](../.github/PUPIL.md).
- **Review:** a [code owner](../.github/CODEOWNERS) reads it. The project is small, so this can take some
  days. Please answer questions in the pull request; new commits need a new approval.
- **Merging:** the change lands as one commit, or as your commits if each stands on its own.
  `master` has no merge commits.
- **Licence:** your contribution is under the [Apache License 2.0](../LICENSE), like the rest of IRIS.
  Send only what you may give away, and name the source of code that isn't yours.

Everyone is expected to follow the [code of conduct](CODE_OF_CONDUCT.md). Please report
security problems [in private](../.github/SECURITY.md).

## Development Setup

### Prerequisites

- **Rust** 1.88 or newer (install via [rustup](https://rustup.rs/))
- **LLVM 23.1.1** (for native compilation features)
- **Git**
- **Node.js 18+** and **npm** (only for VS Code extension development)

### Building

```bash
# Debug build
cargo build

# Release build
cargo build --release

# Run the REPL
cargo run -- repl

# Run a file
cargo run -- run examples/01_basics/hello.iris
```

### Disk space

Cargo keeps every old copy of the test programs. One full test build takes about 9 GB
and the folder once grew to 150 GB. This shows the size, and `--clean` removes the
copies that a newer one has replaced:

```bash
python scripts/build_space.py
python scripts/build_space.py --clean --cap 20   # also a folder still over 20 GB
```

Use the one `target` folder. Do not clean while a build runs.

### Running Tests

```bash
# Run all tests
cargo test

# Run one test program
cargo test --test par_for_parallel_range_loops

# Run tests with output
cargo test -- --nocapture
```

## Before you push

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --test <the tests of what you changed>
python scripts/check_links.py     # if you changed documents
```

`cargo test` runs everything, but takes long; the checks on GitHub do that, too. If your branch
is behind, `git fetch upstream` and `git rebase upstream/master`.

## Coding Standards

### Rust Code

- Follow standard Rust conventions (`rustfmt` defaults)
- Use descriptive variable and function names
- Document public APIs with `///` doc comments
- Avoid `unwrap()` in library code — use proper error handling
- Keep functions focused and reasonably short

### IRIS Code (stdlib, examples)

- Use `snake_case` for functions and variables
- Use `PascalCase` for types (`record`, `choice`)
- Add comments explaining non-obvious logic
- Keep examples self-contained and runnable

### Commit Messages

Follow [Conventional Commits](https://www.conventionalcommits.org/):

```
feat: add pattern matching for tuples
fix: correct string escape handling in parser
docs: update Chapter 5 with new examples
test: add tests for closure captures
refactor: simplify IR lowering pass
```

## Testing

### Test Organization

- **Unit tests**: In each source file via `#[cfg(test)]` modules
- **Integration tests**: In the `tests/` directory, in Rust (`*.rs`) and in IRIS (`test_*.iris`)
- **Example programs**: In `examples/` — should all run without errors

### Writing Tests

Integration tests follow this pattern:

```rust
use iris::{compile, EmitKind};

#[test]
fn my_feature_works() {
    let src = r#"
def main() -> i64 {
    my_feature(42)
}
"#;
    // `EmitKind::Eval` runs the program and returns what it printed,
    // followed by `main`'s return value.
    let out = compile(src, "test", EmitKind::Eval).expect("should run");
    assert_eq!(out.trim(), "84");
}
```

For a test written in IRIS, put a `tests/test_<feature>.iris` file with
`assert(...)` on every result; the corpus runs it on both backends.

### Both backends, generated programs, and sanitizers

IRIS runs programs two ways, natively and in the interpreter, and the two
must agree. Three tests hold them to it:

- **`tests/iris_corpus.rs`** runs every `tests/*.iris` file on both
  backends (`the_two_backends_agree`). A `.iris` test must `assert(...)`
  its results; a test that only prints cannot fail.
- **`tests/differential.rs`** generates programs that combine features
  from a seed and requires identical output from both backends
  (`IRIS_DIFF_SEEDS=1..201` for more seeds). A failing program is kept in
  `target/difftest/seedN.iris`; shrink it with
  `python tools/difftest_reduce.py target/difftest/seedN.iris --differ`
  (or `--native-crash`, or `--compile-error TEXT`) before debugging.
- **`IRIS_SANITIZE=address`** builds native programs with AddressSanitizer,
  runtime and generated code alike (Linux and macOS). CI runs the
  differential tester and the corpus this way (job `sanitize`); from any
  machine with Docker, `tools/sanitize_linux.sh` runs the same job in a
  container.

### Standard library functions need reference tests

Every public function in `src/stdlib/` needs a call in an asserting test.
`tests/stdlib_coverage.rs` checks for missing callers without an exemption list.
This source scan cannot establish that a particular backend ran. Exercise
the API in the relevant suite and check results against an independent
reference such as a published vector, a hand-derived value or a second
implementation. `tests/test_crypto_vectors.iris` and
`tests/test_unicode_reference.iris` show the pattern.

## Project Structure

| Folder | What is in it |
|---|---|
| `src/` | The compiler: `parser`, `lower` (types, and from the syntax tree to IR), `ir`, `pass` (checks and optimizations), `codegen` (LLVM), `interp` (the interpreter), `runtime` (in C, for native programs), `stdlib` (the standard library, in IRIS) |
| `crates/` | Libraries beside the compiler: the window host, TLS, governance and the interface for other languages |
| `tests/` | Integration tests |
| `examples/`, `projects/` | A course in ten stages, and whole programs |
| `benches/`, `benchmarks/` | Small programs to measure the compiler, and comparisons with other languages |
| `fuzz/` | Fuzz targets and their first inputs |
| `docs/` | Documentation; [its index](README.md) |
| `vscode-iris/` | The VS Code extension |
| `installer/`, `packaging/`, `docker/` | Installers, package managers, and an image for Linux |
| `registry/` | The package registry that `iris pkg` uses |
| `scripts/`, `tools/` | Checks for CI and releases, and [tools for development](../tools/README.md) |
| `bindings/` | Python package |
| `linguist/` | Material to have IRIS recognized by GitHub |

## Questions?

Ask in [Discussions](https://github.com/Eclipse-Softworks/IRIS/discussions/categories/q-a). [More ways to get help](../.github/SUPPORT.md).
