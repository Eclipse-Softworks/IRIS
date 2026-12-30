# IRIS for Visual Studio Code

[IRIS](https://github.com/Eclipse-Softworks/IRIS) is a statically typed programming language for programs that calculate, control and learn. This extension shows mistakes while you type, runs and debugs programs, and installs the compiler for you.

![A misspelled field, with the correction in the message](https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/master/vscode-iris/images/errors.png)

## Start

1. Install this extension and open a file that ends with `.iris`.
2. If IRIS is not on your computer yet, press **Install IRIS** in the message. It needs no administrator rights. On Windows it also brings what you need to build programs.
3. Press `Ctrl+F5`.

```iris
def main() -> i64 {
    println("Hello, IRIS!")
    0
}
```

**Get started with IRIS** on the Welcome page leads through the rest, and the [book](https://github.com/Eclipse-Softworks/IRIS/blob/master/docs/BOOK.md) teaches the language.

## Write

![The fields and methods of a value, while the line is being written](https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/master/vscode-iris/images/suggestions.png)

- **Mistakes** are marked while you type, and many come with a correction that you apply with `Ctrl+.`.
- **Suggestions** know the fields and methods of a value, the variants of a choice, your files and the standard library. If you choose something from a module that the file does not use yet, its `bring` line is added.
- **Point at anything** to see its type, its description and, for keywords, an example.
- **Find your way:** `F12` goes to the definition, also into the standard library. `Ctrl+T` finds a function or type in the whole project, and `Ctrl+F12` on a trait shows the types that implement it.
- **Rename, find references, outline, formatting** and hints with the types that you did not write.

## Run and test

- `Ctrl+F5` runs the file and shows its output. The play button becomes a stop button; `Shift+F5` stops the program, too.
- **Testing** in the side bar lists every function that begins with `test_`. Run or debug one, a file or all of them.
- **IRIS: Profile File** shows where the time goes, with a flame graph.
- **IRIS: New Project from Template...** begins a window, a command line tool, a server, a robot or a controller.

## Debug

![Stopped at a breakpoint, with the variables beside the code](https://raw.githubusercontent.com/Eclipse-Softworks/IRIS/master/vscode-iris/images/debugging.png)

Click beside a line to set a breakpoint and press `F5`. You see the variables, and you can also **step backwards**. Without a breakpoint, `F5` runs the program at full speed.

There are two ways to debug:

| | Recorded (the usual one) | Native |
|---|---|---|
| Needs | nothing else | GDB 14 or newer |
| How it works | runs the program to its end, then lets you walk through what happened | stops the real program |
| Good for | programs that end by themselves | windows, servers and long calculations |
| Start it with | `F5` | **IRIS: Debug Native Binary**, or the setting `iris.debug.native` |

<details>
<summary><b>More about debugging</b>: conditions, launch configurations, attaching</summary>

- A condition compares local values, such as `count >= 3`. Hit counts can be `3`, `>=5` or `%2`. A logpoint is written `count = {count}`.
- In a recorded run, everything the program does has happened before the first stop. Changing a value changes only what you see, and going back does not print again.
- Turn on **All Exceptions** under Breakpoints to see the place of a runtime error.
- **IRIS: Debug File and Stop on Entry** stops at the first line. **Debug Function** above a function without parameters debugs only that one.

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

</details>

## Commands

Open the command palette with `Ctrl+Shift+P` and type `IRIS`.

<details>
<summary><b>All commands</b></summary>

| Command | Keybinding | Description |
|---------|------------|-------------|
| **IRIS: Install IRIS** | — | Install the compiler for your user, without administrator rights |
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
| **IRIS: Run Benchmarks** * | — | Run `iris bench` on the active `.iris` file |
| **IRIS: Profile File** | — | Time of each function and a flame graph, from the interpreter (`iris profile`) |
| **IRIS: Build for a Recorded Run…** * | — | Build, record one run, build again for it (`--pgo-generate`, `--pgo-use`) |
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
| **IRIS: Show IR Output** * | — | Display the compiler's SSA IR |
| **IRIS: Show LLVM IR Output** * | — | Display the generated LLVM IR |
| **IRIS: Show Graph / CUDA / SIMD Output** * | — | Inspect these forms beside the source; **Show Compiler Output...** offers all of them |
| **IRIS: Show Typed Analysis** * | — | Functions, types and effects of the file as JSON (`iris meta`) |
| **IRIS: Explain Error Code** | — | Look up `E0xxx` explanations with `iris explain` |
| **IRIS: Show Version Info** | — | Show compiler version, git commit, build date, and target |

\* Hidden until you turn on `iris.expertCommands`.

</details>

<details>
<summary><b>Snippets</b></summary>

Scaffold current language patterns including native desktop UI apps (`uiapp`, `uiowned`, `uisvg`, `uicard`, `uimodal`, `uispring`, `uicamera`, `uicanvas`), ownership/borrowing/RAII (`copyrecord`, `pubcopyrecord`, `impldrop`, `implclone`, `borrowfn`, `move`, `ref`, `refmut`, `derefmut`), const generics (`constgen`), traits and trait objects (`trait`, `traitg`, `impl`, `dyn`), effects/handlers (`handle`, `handleresume`, `pure`, `withpure`), speculation (`speculate`, `tx`), wrapping arithmetic (`wrap`), raw strings (`rstr`), `??` coalescing (`coalesce`), compile-time assertions (`staticassert`), async/await and structured task groups, differentiable tensors, SQLite/JSON/HTTP (`sql`, `json`, `httpserv`), uncertainty (`uncertainty`), preprocessor (`ifdef`), ROS 2, LLM clients, typed metaprogramming, checked networking, FFI, embedded firmware (`embedded`), GC inspection (`gcstats`), assertion-backed tests, and newer library parts: `kvstore`, `serial`, `neuralnet`, `boost`, `kalman`, `dqn` and `args`. The compiler's test suite compiles every snippet. A snippet for the inside of a function leaves out the `bring` line; **Quick Fix** adds it.

</details>

## Settings

<details>
<summary><b>All settings</b></summary>

| Setting | Default | Description |
|

</details>

## Compiler

The extension uses the compiler for everything it knows about your program. It looks for it in the open project, `IRIS_HOME`, `~/.iris/bin`, `~/.cargo/bin`, the usual folders for programs and `PATH`. To choose another one, use **IRIS: Select / Auto-Detect Compiler Executable**. **IRIS: Run Toolchain Doctor** tells what is missing.

VS Code 1.85 or newer is needed. Older compilers work, without what they do not know yet.

<details>
<summary><b>Known limits</b></summary>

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

</details>

## Help and contributing

Something is wrong or missing? [Open an issue](https://github.com/Eclipse-Softworks/IRIS/issues). The [guide for contributors](https://github.com/Eclipse-Softworks/IRIS/blob/master/docs/CONTRIBUTING.md) tells how to begin.

Run `npm ci` in `vscode-iris`, then `npm run typecheck`, `npm test`, `npm run compile` and `npm run package`. With VS Code installed and the debug compiler built, `npm run test:host` exercises F5, Test Explorer, CodeLens, language-server restarts and diagnostics in a temporary profile. Set `VSCODE_EXECUTABLE` or `IRIS_EXE` for nonstandard executable locations. Set `IRIS_TEST_NATIVE=1` to exercise native debugging too.

[Changes](https://github.com/Eclipse-Softworks/IRIS/blob/master/vscode-iris/CHANGELOG.md) · [License: Apache-2.0](https://github.com/Eclipse-Softworks/IRIS/blob/master/LICENSE)
