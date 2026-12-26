![IRIS](icon.png)

# IRIS Language for Visual Studio Code

Full-featured IDE support for the [IRIS programming language](https://github.com/Eclipse-Softworks/IRIS) — syntax highlighting, Language Server Protocol, debugging, REPL, and more.

![VS Code](https://img.shields.io/badge/VS%20Code-1.85+-blue?logo=visualstudiocode)
![License](https://img.shields.io/badge/license-Apache--2.0-blue)
![Extension](https://img.shields.io/badge/extension-1.3.0-orange)
![Compiler](https://img.shields.io/badge/compiler-1.1.0--rc6-purple)

---

## Features

### Syntax Highlighting

Rich TextMate grammar for `.iris` files — preprocessor directives (`#ifdef`/`#define`), comments (`///`, `//`, `/* ... */`), strings, f-strings, raw strings (`r"..."`), char literals, binary/hex/underscore numeric literals (`0b1010`, `1_000_000`), attributes, model DSL blocks, keywords (including `copy record`, `mut`, `self`, `Self`, `and`/`or`/`not`), macros (`name!`), built-in traits (`Drop`, `Clone`, `Copy`, `Eq`, `Ord`, `Hash`, `Show`, `Default`), all built-in types and compiler builtins, and `std.*` modules.

### Language Server Protocol (LSP)

Powered by the IRIS compiler's built-in language server:

- **Hover** — full signatures, generic parameters, docs, declared/inferred effects, and unsafe-region status for functions, traits, effects, fields, and builtins; every keyword and type explains its rules, the idiomatic form, and a runnable example (each example is compiled and run by the compiler's test suite)
- **Completions** — context-aware functions, fields, types, traits, keywords, and every registered standard-library module; keyword, type and builtin items show their documentation. Functions, records and choices of the standard library and of brought files appear with their signatures while the file does not compile yet. Choosing one from a module you have not brought adds its `bring` line (after three letters)
- **Diagnostics** — exact-range compiler errors plus dead/unused, unreachable, unsafe, possible-infinite-loop, and best-practice warnings; unnecessary code is faded by VS Code
- **Go to Definition** / **Peek Definition** — also into the standard library, whose source opens read-only
- **Document Symbols** — outline view and breadcrumbs
- **Signature Help** — parameter hints as you type
- **Formatting** — deterministic, comment/literal-preserving, parse-safe format on save with configurable indentation and line width
- **Inlay Hints** — inline inferred binding hints on `val` / `var`
- **Code Actions** — auto-fix missing semicolons, type casts, naming conventions, and more

### Debug Adapter Protocol (DAP)

**F5 without a breakpoint runs the program at full speed**, with its output in the Debug Console as it is printed. There is nothing to stop at, and recording a large program first takes long. Set `iris.debug.runWithoutBreakpoints` to `false`, or `"noDebug": false` in a launch configuration, to record every run, for example to look at the variables after a runtime error.

To stop in a program, open a saved `.iris` file, click the gutter beside an executable statement and press **F5**. To pause without setting a breakpoint, choose **IRIS: Debug File and Stop on Entry**. Click **Debug Function** above a zero-argument helper to trace that function directly. These actions also appear in the editor and Explorer **IRIS** menus.

**Compiler selection matters.** The extension launches `iris dap` and `iris lsp` from the selected compiler. The VSIX contains the editor integration. For the debugger and language-server fixes in this revision, build the matching compiler with `cargo build --bin iris` in the repository root and select `target/debug/iris` (`iris.exe` on Windows) with **IRIS: Select / Auto-Detect Compiler Executable**. **IRIS: Diagnose Toolchain** shows the resolved path.

**Trace mode** records the program once, then replays the recorded source lines. Nothing appears until the recorded run has ended, and side effects can happen before the first stop. Use it for programs that end by themselves. Choose native mode for interactive or long-running programs, such as one with a window.

- Set breakpoints in the main file or local files loaded with `bring`. Conditions support local comparisons such as `count >= 3`. Hit counts include `3`, `>=5` and `%2`. Use `count = {count}` for a logpoint.
- Inspect locals, switch stack frames to evaluate watches in the caller, or step back. Changing a displayed value affects that snapshot only. Rewinding does not print program output again.
- Enable **All Exceptions** in the Breakpoints view to inspect the failing frame. Continue to finish the session and report the exit status.
- Restart reloads the program from disk.

To keep a reusable launch configuration, add this object to `configurations` in `.vscode/launch.json`. Relative paths resolve from the workspace folder. The default working directory is the program directory.

```json
{
  "type": "iris",
  "request": "launch",
  "name": "Trace current file",
  "program": "${file}",
  "stopOnEntry": true
}
```

Add `"entryFunction": "test_count"` to trace a specific zero-argument function. For a native launch use `"native": true`. `args` works in a native session and in a run without breakpoints; without it, `iris.run.args` is used. Named entry points require trace mode.

**Native debugging** (`"native": true` in the launch configuration, the
**IRIS: Debug Native Binary** command, or the `iris.debug.native` setting)
builds the program with DWARF debug information (`iris build -g`, `-O0`) and
runs it under GDB 14+'s DAP mode through the same `iris` adapter:

- Breakpoints on `.iris` lines, including in brought modules
- Step In / Over / Out, Continue, Pause and backwards: Step Back and Reverse
- Call stacks with IRIS function names and lines
- Function arguments, `val`/`var` locals, and loop-carried `var`s with DWARF types for scalars, `str`, `record`, `enum`, fixed scalar arrays, `option`, `result`, `tuple`, `list`, `map`, and `ptr` fallback
- Native `attach` (`"request": "attach"` with `"processId"` / `"pid"` or `"target"`, e.g. `"localhost:3333"`) to binaries built with `iris -g build` (or the **iris: build-debug** task)

Set `iris.debug.nativeAdapter` to use another adapter such as `lldb-dap`. Double-quote executable paths containing spaces. For a running binary, select **IRIS: Attach Native Process** in the launch configuration snippets and enter the PID when prompted. A remote attach configuration uses `target` in place of a PID.

### Test Explorer

Open **Testing** to discover top-level, zero-argument `test_*` functions. Discovery reads files in small batches and skips build and dependency directories. Refresh the tree after changing the workspace. CodeLens and Testing use the same function names and ranges.

Run or debug a test, file, or workspace. The extension uses `iris test --exact` when available. Older compilers use `--filter`, which can also run similarly named tests. Debug sessions run one at a time. Continue to the end for the result. An early stop or an older adapter that provides no exit status cannot establish a pass.

The `iris` tasks `check-file` and `test-file` target the active file. Set `testName` on a `test-file` task to run exactly one function with a matching compiler.

### Run and stop

**Run File** (`Ctrl+F5`) saves every changed `.iris` file, runs the program and shows its output as it comes. While it runs, the play button is a stop button, the status bar shows the program's name, and `Shift+F5` ends it together with everything it started. Running again restarts it. A program that has not changed starts without being built again (compiler from 25 December 2026 or later).

**Run File with Arguments…** asks for the program's arguments and remembers them for the file. Set `iris.run.args` to give the same ones to every run.

### Profile, document, optimize

- **Profile File** runs the program in the interpreter and shows a table of functions and a flame graph.
- **Generate Documentation** shows a page made from the `///` comments, which you can save as HTML.
- **Build for a Recorded Run…** builds the program with counters, lets you use it once, and builds it again for what it did most.

### Diagnostics and compiler output

**IRIS: Check File** runs the compiler without linking. Open **Problems** to jump to a reported span, including in a brought file. Use **Quick Fix** on an IRIS error to explain its code. Build, check and compiler output commands show cancellable progress. **Run File in Terminal** accepts interactive input. Compiler previews use the full source path, so identically named files in different directories have separate views.

### Commands

| Command | Keybinding | Description |
|---------|------------|-------------|
| **IRIS: Run File** | `Ctrl+F5` | Run the current `.iris` file |
| **IRIS: Run File with Arguments…** | — | Ask for the program's arguments, then run |
| **IRIS: Stop Running Program** | `Shift+F5` | End the program and everything it started |
| **IRIS: Run File in Terminal** | — | Run with keyboard input |
| **IRIS: Check File** | — | Show compiler diagnostics for a single file |
| **IRIS: Debug File and Stop on Entry** | — | Pause at the first trace point |
| **IRIS: Debug Function…** | — | Pick a zero-argument entry point |
| **IRIS: Build Binary** | — | Compile to a native executable |
| **IRIS: Build GUI Binary** | — | Compile with `--gui` (Windows GUI subsystem, no console window) |
| **IRIS: Bundle Standalone Application...** | — | Package icons, assets, and `iris_ui_host` via `iris bundle` (`dir`/`zip`/`inno`/`app`/`appimage`/`--install`) |
| **IRIS: Debug File** | `F5` | Stop at breakpoints in a recorded run (or natively, with `iris.debug.native`); without breakpoints, run at full speed |
| **IRIS: Debug Native Binary** | — | Build with debug info and debug the native executable under GDB |
| **IRIS: Check Project** | — | Run static type, borrow, and effect checks without linking (`iris check`) |
| **IRIS: Watch File...** | — | Re-run, test, or check on every save (`iris watch`) |
| **IRIS: New Project from Template...** | — | Scaffold a new project (`ui`, `app`, `cli`, `server`, `ros2`, `controller`) |
| **IRIS: Run Tests in File** | — | Run every `test_*` function in the file |
| **IRIS: Run All Workspace Tests** | — | Run the workspace test suite |
| **IRIS: Format Workspace** | — | Format workspace `.iris` files |
| **IRIS: Check Formatting** | — | Verify formatting with `iris fmt --check` |
| **IRIS: Run Benchmarks** | — | Run `iris bench` on the active `.iris` file |
| **IRIS: Profile File** | — | Time of each function and a flame graph, from the interpreter (`iris profile`) |
| **IRIS: Build for a Recorded Run…** | — | Build, record one run, build again for it (`--pgo-generate`, `--pgo-use`) |
| **IRIS: Generate Documentation** | — | Show documentation from `///` comments (`iris docs`) |
| **IRIS: Build Embedded Bundle...** | — | Emit allocation-free bare-metal bundles (`cortex-m4f`, `cortex-m33`, `esp32-c3`, `esp32`, `arduino-uno`) |
| **IRIS: Generate FFI Bindings...** | — | Generate `.iris` bindings from C/C++ `.h`/`.hpp` headers (`iris bindgen`) |
| **IRIS: Package Manager...** | — | Run any `iris pkg` command, each with a description |
| **IRIS: Run Toolchain Doctor** | — | Diagnose compiler, LLVM-C, linker, debugger, and SDK setup (`iris doctor`) |
| **IRIS: Set Up Toolchain…** | — | Install optional parts: linker, UI, machine learning, WebAssembly (`iris setup`, asks first) |
| **IRIS: Check for Compiler Updates** | — | Ask whether a newer compiler exists (`iris upgrade --check`) |
| **IRIS: Collect Bug Report** | — | Package minimal compiler diagnostics locally (`iris bug-report`) |
| **IRIS: Open REPL** | — | Launch an interactive IRIS session |
| **IRIS: Restart Language Server** | — | Restart the LSP server |
| **IRIS: Stop Language Server** | — | Stop the LSP server |
| **IRIS: Select / Auto-Detect Compiler Executable** | — | Choose or auto-detect the `iris` binary (`target/`, `IRIS_HOME`, `~/.iris/bin`, `~/.cargo/bin`, `PATH`) |
| **IRIS: Show IR Output** | — | Display the compiler's SSA IR |
| **IRIS: Show LLVM IR Output** | — | Display the generated LLVM IR |
| **IRIS: Show Graph / CUDA / SIMD / Compiler Output...** | — | Inspect any `--emit` output side-by-side |
| **IRIS: Show Typed Analysis** | — | Functions, types and effects of the file as JSON (`iris meta`) |
| **IRIS: Explain Error Code** | — | Look up `E0xxx` explanations with `iris explain` |
| **IRIS: Show Version Info** | — | Show compiler version, git commit, build date, and target |

### Snippets

Scaffold current language patterns including native desktop UI apps (`uiapp`, `uiowned`, `uisvg`, `uicard`, `uimodal`, `uispring`, `uicamera`, `uicanvas`), ownership/borrowing/RAII (`copyrecord`, `pubcopyrecord`, `impldrop`, `implclone`, `borrowfn`, `move`, `ref`, `refmut`, `derefmut`), const generics (`constgen`), traits and trait objects (`trait`, `traitg`, `impl`, `dyn`), effects/handlers (`handle`, `handleresume`, `pure`, `withpure`), speculation (`speculate`, `tx`), wrapping arithmetic (`wrap`), raw strings (`rstr`), `??` coalescing (`coalesce`), compile-time assertions (`staticassert`), async/await and structured task groups, differentiable tensors, SQLite/JSON/HTTP (`sql`, `json`, `httpserv`), uncertainty (`uncertainty`), preprocessor (`ifdef`), ROS 2, LLM clients, typed metaprogramming, checked networking, FFI, embedded firmware (`embedded`), GC inspection (`gcstats`), assertion-backed tests, and newer library parts: `kvstore`, `serial`, `neuralnet`, `boost`, `kalman`, `dqn` and `args`. The compiler's test suite compiles every snippet. A snippet for the inside of a function leaves out the `bring` line; **Quick Fix** adds it.

### Code Lens & Status Bar

- **Status bar** shows the active IRIS compiler version with a rich tooltip (git commit, branch, build date, target triple, rustc version).

---

## Requirements

- **VS Code** ≥ 1.85
- **IRIS compiler** — automatically discovered from open workspace/ancestor `target/{release,debug}`, `IRIS_HOME`, `~/.iris/bin`, `~/.cargo/bin`, standard OS install folders, or `PATH` (or configure `iris.executablePath`)

Install IRIS from [github.com/Eclipse-Softworks/IRIS/releases](https://github.com/Eclipse-Softworks/IRIS/releases) or build from source:

```bash
git clone https://github.com/Eclipse-Softworks/IRIS.git
cd IRIS
cargo build --release
```

---

## Extension Settings

| Setting | Default | Description |
|---------|---------|-------------|
| `iris.executablePath` | `"iris"` | Path or directory for the `iris` binary (`"iris"` or `"auto"` auto-detects workspace/system installs) |
| `iris.maxNumberOfProblems` | `100` | Maximum diagnostics shown in the Problems panel |
| `iris.formatOnSave` | `false` | Auto-format `.iris` files on save |
| `iris.format.indentSize` | `4` | Formatter indentation width |
| `iris.format.maxLineWidth` | `100` | Preferred line width for safe comma-boundary wrapping |
| `iris.trace.server` | `"off"` | Trace LSP communication (`off` / `messages` / `verbose`) |
| `iris.inlayHints.enabled` | `true` | Enable inlay hints |
| `iris.inlayHints.typeHints` | `true` | Show inferred binding hints on `val` / `var` bindings |
| `iris.codeLens.enabled` | `true` | Show run and debug actions above declarations |
| `iris.codeLens.functions` | `true` | Show Debug Function above zero-argument helpers |
| `iris.debug.stopOnEntry` | `false` | Stop at the first executable trace point when debugging |
| `iris.debug.native` | `false` | Make **IRIS: Debug File** debug the native binary under GDB |
| `iris.debug.runWithoutBreakpoints` | `true` | F5 runs the program at full speed when it has no breakpoint |
| `iris.debug.nativeAdapter` | `""` | Native DAP adapter command (sets `IRIS_NATIVE_DAP`), e.g. `lldb-dap` |
| `iris.build.debugInfo` | `false` | **IRIS: Build Binary** emits DWARF debug info (`-g`) |
| `iris.run.args` | `[]` | Arguments for the program when you run or debug it without giving any |
| `iris.showTimingOnRun` | `true` | Show compile + run elapsed time |
| `iris.sandbox` | `false` | Pass `--sandbox` (deny filesystem, network, FFI, process) |
| `iris.noCache` | `false` | Pass `--no-cache` |
| `iris.strictEffects` | `false` | Pass `--strict-effects` |
| `iris.strictOwnership` | `false` | No longer needed: the compiler always checks ownership |
| `iris.defines` | `[]` | Preprocessor `-D NAME[=VALUE]` symbols passed to the compiler |
| `iris.target` | `""` | Target preset/triple for **IRIS: Build Binary** |
| `iris.simd` | `false` | Pass `--simd` (AVX2/NEON vector kernels & loop vectorization) |
| `iris.gpu` | `""` | Pass `--gpu <api>` (`cuda` or empty) |
| `iris.build.gui` | `false` | Pass `--gui` on **IRIS: Build Binary** |
| `iris.bundle.release` | `true` | Prefer release `iris_ui_host` when bundling apps |

---

## Quick Start

1. Install the IRIS compiler and ensure `iris` is on your PATH.
2. Install this extension from the VS Code Marketplace.
3. Open any `.iris` file — the language server starts automatically.
4. Press `Ctrl+F5` to run, or use `F5` to debug. **Get started with IRIS** on the Welcome page leads through the rest.

```iris
// hello.iris
def main() -> i64 {
    print("Hello, IRIS!");
    return 0
}
```

---

## IRIS Language at a Glance

```iris
// Records, generics, and pattern matching
record Point { x: f64, y: f64 }

choice Shape {
    Circle(f64),
    Rect(f64, f64),
}

def area(s: Shape) -> f64 {
    return when s {
        Shape.Circle(r) => 3.14159 * r * r,
        Shape.Rect(w, h) => w * h,
    }
}

def main() -> i64 {
    val c = Shape.Circle(5.0);
    val r = Shape.Rect(3.0, 4.0);
    print(concat("Circle area: ", to_str(area(c))));
    print(concat("Rect area: ", to_str(area(r))));
    return 0
}
```

IRIS includes strong static typing, ownership/borrowing, effect checking,
algebraic data types, closures, traits and trait objects, generics, pattern
matching, structured concurrency, reverse-mode autodiff/tensors, native and ORC
JIT execution, metaprogramming, governed evolution, networking, ROS 2, AIS/ML,
multi-module projects, and a broad standard library.

---

## Known Limits

- The trace debugger shows nothing until the recorded run has ended, so a
  program that keeps running never reaches its breakpoints there. Use native
  debugging for it.
- `iris evolve` and its relatives have no command here. They need the SHA-256
  of a constitution file that you pin yourself, so run them in a terminal or a
  task.
- Native debug sessions need GDB 14+ (tested on Windows with GDB 17.1) or
  another adapter via `iris.debug.nativeAdapter`. Stepping back runs the program
  again up to the line before: files, sockets and processes are used once more,
  and only the first thread of a program that the session launched under GDB can
  go back. On Windows, LLVM `lldb-dap` requires its Python DLL on `PATH`.
- Native toolchain requirements depend on the target. Supported Windows MinGW
  builds link directly with `ld.lld`; consult the repository requirements and
  portability documentation for other targets.
- External ML SDKs, ROS 2 installations, and physical boards require their
  corresponding deployment dependencies and validation.

---

## Contributing

Run `npm ci` in `vscode-iris`, then `npm run typecheck`, `npm test`, `npm run compile` and `npm run package`. With VS Code installed and the debug compiler built, `npm run test:host` exercises F5, Test Explorer, CodeLens, language-server restarts and diagnostics in a temporary profile. Set `VSCODE_EXECUTABLE` or `IRIS_EXE` for nonstandard executable locations. Set `IRIS_TEST_NATIVE=1` to exercise native debugging too.

Contributions welcome! See [CONTRIBUTING.md](../docs/CONTRIBUTING.md).

---

## License

[Apache-2.0](../LICENSE)
