# Changelog

All notable changes to the IRIS programming language are documented here.

This project follows [Keep a Changelog](https://keepachangelog.com/) conventions.

---

## [Unreleased]

- In an `impl`, an unknown `this` or a bare field name now points to `self` or `self.field`. A method missing its receiver gets an explanation.
- The compiler suggests `[1, 2]` for `vec![1, 2]` and `list<i64>` for `i64[]`.
- Parser errors now show IRIS spellings for common loop, conditional, binding, type, conversion and operator mistakes. Suggested edits preserve surrounding code.
- **`i--` is now an error (E0005).** When the next line began with `i`, IRIS read both lines as `i - (-i)` and doubled the value. Write `i = i - 1` to decrement it. To subtract a negative value, separate the signs as in `a - -b`.
- `iris test` builds each selected file once and runs each test in its own process.
- `iris test` leaves colour codes out of redirected reports and honours `NO_COLOR`.

## [1.1.0-rc8] — 2026-12-30

A release candidate with corrections and a better editor. The language and its library are still [frozen](STABILITY.md#final-stabilization).

- **`ok(())` for work that succeeds without a value.** A function can return `result<unit, str>`, and `ok(()) =>` matches it. `()` is the value of `unit`, which is what a function without a return type gives. This is [an exception](STABILITY.md#sixth-exception-2026-12-30) to the freeze: the type was there, but its value could not be written.
- **Installing with Scoop ends without an error.** The folder for the PowerShell completions was missing, so the last step printed one, although IRIS was installed.

### Errors that disappeared

- **A `main` that returns an `err` has failed.** The program writes the error to standard error and ends with exit code 1. Before, it wrote nothing and ended with 0. **A script can notice this:** it now sees the failure.
- **Only a whole number that `main` returns is the exit code.** Text, a list or a record ended the program with a random one, and `true` with 1; these are 0 now.
- **`async def main` and a `main` with parameters are errors (E0133).** The first never ran, and the second got random values. Wait for the `async` work in `main`: `def main() -> i64 { await run() }`.
- **A `result` that nobody looks at gets a warning (W0007).** Add `?`, look at it with `when`, or write `val _ = save()` if it does not matter.
- **Warnings name a file as errors do,** from the folder you are in, also if you came there by a link. They gave the full path.
- **`einsum` compares the sizes of its tensors** while compiling (E0204), as the specification says. `einsum("ij,jk->ik", a, b)` of a 2x3 and a 4x5 matrix was accepted.
- **`iris test` reports functions with `@test`** whose names do not begin with `test_`. It passed over them and reported success. Tests can return a `result`: `ok(())` passes, an `err` fails with its text.

### The editor

- **Writing in larger programs is quicker.** The language server answers while it checks, checks only the newest text, and no longer does the work for brought modules twice. In an accounting program with a window, suggestions after ten quick letters took about 18 s and take 0.01 s; the check after a change takes 0.5 s instead of 1.8 s.
- **Search in the whole project** (`Ctrl+T`), and from a trait to the types that implement it (`Ctrl+F12`).
- **Suggestions after a dot know methods** and, after the name of a choice, its variants.
- **Go to Definition opens your other files on Windows.** Their address was wrong.
- **Folders with letters such as `é` work.** Each `bring` of your own files was marked as an error there, also with such a user name.
- **The debugger shows the element of a loop** by its name, does not stop in a loop before it begins, and hides the compiler's helper variables.
- **VS Code extension 1.4.0** installs the compiler if there is none, and lists the commands for work on the compiler only with `iris.expertCommands`.

## [1.1.0-rc7] — 2026-12-29

A release candidate with one correction. The language and its library are still [frozen](STABILITY.md#final-stabilization).

- **Homebrew, Scoop and the extension stores get release candidates, too,** beginning with this one. Before, they stayed at 1.0.0-rc3.

### Correctness fixes that change accepted programs

- **`2 ** 3` is an error.** IRIS has no power operator. It read this as `2 * (*3)` and gave 6 without a word. The error (E0005) points to `pow(2, 3)`. To multiply by what a reference `b` points to, write `a * *b` with a space, as `iris fmt` does; `a ** b` was accepted for that before. If a line starts with `**`, end the one before with `;`. [Issue 30](https://github.com/Eclipse-Softworks/IRIS/issues/30).

## [1.1.0-rc6] — 2026-12-29

A release candidate: complete, frozen and not yet signed. Everything below since
[1.0.0-rc3](https://github.com/Eclipse-Softworks/IRIS/releases/tag/v1.0.0-rc3) belongs to it.

- Language features are frozen at 1.1.0-rc6 for [final stabilization](STABILITY.md#final-stabilization). Regression checks now compare the compiler and standard library against the reviewed RC6 inventory. Thirteen library modules are [an exception](#learning-planning-and-device-modules-2026-12-25).

### Faster start, calls into C, telemetry and the editor (2026-12-25)

- **Programs start faster.** `iris run` and F5 keep the finished program and use it again until something changes. A small program that took 1.6 s to start again takes 0.02 s ([measurements](known-issues.md)). `--no-cache` or `IRIS_NO_CACHE=1` compiles again. The cache in `~/.iris/cache` takes at most 400 MB for programs and 512 MB for compiled parts; you can delete it at any time.
- **`std.ffi` calls every kind of C function.** An `f64` argument reaches C as a `double` and an `f32` as a `float`; before, both arrived in the wrong register and the result was wrong. A C function of your own that took the bits of an `f64` as an `int64_t` has to take a `double` now, or get the bits from a memory cell (`out_set_f64`, then `out_i64`). `c_call_i32`, `c_call_f64`, `c_call_f32`, `c_call_bool`, `c_call_i64` and `c_call_void` take typed arguments and give an error for a missing function. New: `lib_has`, `lib_open_any`, `out_f64s`, `out_i64s`, `out_from_f64s`, `out_from_i64s`, `OwnedLib` and `OwnedCell`. See the [reference](stdlib-reference.md#ffi) and [known limits](known-issues.md).
- **Memory cells (`out_new`) may be used by several threads,** and a very large index no longer reads outside of them. Both could end a native program.
- **`std.telemetry` is new:** a clock in microseconds, meters with percentiles, rates, and the processor time and memory of the program. See the [reference](stdlib-reference.md#telemetry).
- **`ui_native_camera_timing`** tells how old the newest camera picture is and how many were lost. The small picture from `ui_native_camera_sample_grid` has less noise.
- **VS Code extension 1.3.0** completes and explains the standard library, starts programs without the debugger when there is no breakpoint, and has snippets that all compile.

### Self-evolution is judged by the result (2026-12-29)

- **Fresh, secret tasks for every candidate.** The given cases never change, so a candidate that had learned them by heart passed all seven gates; one such controller drove its cart 66 m off the track. `iris evolve`, `evolve-search --promote` and `evolve-serve` take `--judge`, a small IRIS program that sets new random tasks, lets the running version and the candidate solve the same ones, and measures what came of them. `iris evolve-live` does this without a judge, on a copy of its plant. [How it works](governed-evolution.md#judging-by-the-result).
- **An upgrade whose results are worse is undone,** also when it breaks no rule. `evolve-live` lets the replaced controller drive a copy beside the real one; `evolve-serve` compares the cost of the work before and after (`rate` in the judge, or `POST /outcome`); a program has `evolve_judge` and `evolve_report` in `std.evolve`.
- **`evolve-live` refuses more than before.** A controller that would leave the rating is now found in its trials and never drives. For a plant that acts on the outside world give a `--model`. `--search` also offers its law kept within the rating.
- **`--min-improved-steps 0` works.** It should accept a version that does as well as the running one, but refused every one with an equal score.
- **In Rust** `ServeOptions`, `LiveConfig` and the two promotion receipts have new fields.

### Upgrades, ROS 2, debugging and a faster interpreter (2026-12-27)

- **An upgrade keeps state of nearly every type:** maps, lists of records, options, choices, tuples, fixed arrays, and what an `atomic` or a `mutex` holds. Before, only plain numbers, text, lists of them and flat records were carried over, and the rest started afresh. Functions, channels, tasks, tensors and records with `Drop` still do. Scenarios can set such state as JSON. See [governed evolution](governed-evolution.md).
- **ROS 2: long calculations no longer hold messages up.** `context_serve` gives a context a thread of its own, several threads can ask for events, and `group_create` keeps the events of some sources to one thread at a time. QoS has a deadline, a lifespan and liveliness, with `EVENT_QOS` when one is missed or does not match. `tf_wait` waits for a transform. `build_ros2_bridge.py` works with the 2026 Windows release of Humble. See [ROS 2 in IRIS](ros2-build.md).
- **Native programs can be debugged backwards.** Step Back and Reverse work under GDB, which cannot do that itself on Windows: the program is run again up to the line before. [What to know first](known-issues.md).
- **`iris profile` measures the threads of a program** too, in the table, the flame graph and the folded stacks.
- **The interpreter is 17 to 32 times faster** in programs that only calculate, and about 3 times in one that also works with lists and records ([measurements](known-issues.md#rc1-capability-boundaries-2026-09-01)). Its results and errors are the same. A function that records gradients with `tape` runs at the old speed.
- **A list or map constant costs nothing where it is not used.** Every function of a program built every such constant at its start, those of the library too: with an unused `const N: list<i64> = [1, 2, 3]` in the file, `fib(30)` took 160 ms in native code and takes 2 ms now, as it does without the constant. The interpreter took 30 times as long as without the constant, and no longer does. A function makes only the constants it reads. **A program can notice this:** a function that a constant calls (`const X: i64 = f()`) ran at the start of every function, and now runs only where `X` is read, or not at all. If your program needs what `f` prints, or needs it to stop the program, call it in `main`.
- **Mistakes in constants are all reported at once,** each at its own line; only the first was. A constant that calls a function of a brought file named like a built-in (`const K: i64 = abs(-3)`) no longer recurses forever, and `static_assert` after a `handle` no longer takes a constant for a variable (E0130).
- **Maps with whole numbers as keys are faster** in native code: a program that counts in a `map<i64, i64>` took 1.78 s and takes 0.10 s. While the values are `i64` too, the map is a flat table that finds a key by the number itself, no longer by its text.
- **Threads that create many values no longer hold each other up** in native code. Every new, copied or freed value waited for one lock of the whole program, and so did every change of a map, so more threads made such a program slower. Eight threads that build and count trees took 1.28 s for work that takes 0.04 s now. Each thread has memory of its own, and each list and map its own lock.
- **A `par for` starts in 0.05 ms** in a native program, not in 0.66: its threads stay and wait for the next one.
- **A `par for` waits less for a slow thread.** Its threads take the next share of the work when they are ready for it, and the thread that starts the loop works, too. Before, one thread that got no processor for a few milliseconds held up all the others.
- **Programs with threads end cleanly on Windows** with the newest MSYS2. Its thread library ended a finished program with 0xC0000409 when one of the threads was still waking up.
- **A shared library can be unloaded** while threads that have used it are still there. On Linux the program crashed when such a thread ended.
- **Building for the Arduino Uno no longer crashes when a second LLVM is installed.** LLVM 23.1.1 for Windows cannot make code for it, so IRIS looked into the other one and unloaded it again, which ended the compiler with 0xC0000005 while other threads were compiling. It stays loaded now. Two threads that compiled for different processors for the first time could crash as well; all processors are set up before the first use now.
- **Interpreted threads have as much stack as the main program.** Deep recursion in a `par for` or `spawn` could end the interpreter.
- **Filling a list from other lists is faster** in native code: `for i in 0..n { push(out, table[source[i] to i64]) }` looks at the lists once, not in every pass. Indexes that go up or down evenly, such as `source[last - i]`, are checked once for the whole loop.
- **Counting in a list is faster** in native code: `if text[i] == 10 { n = n + 1 }` looks at many elements at a time, also in lists with more than 100 million.
- **Small fixed arrays of `f64` use vector instructions** in native code: a short loop over neighbours becomes one operation on four numbers. The results are the same to the last bit.
- **`input_bytes` reads a large file faster** in native code. On Windows the file is mapped into memory, elsewhere several threads read it. A program that reads 1 GB and counts its lines takes 0.55 s.
- **An `atomic<i64>` has no lock** in native code, as the book says: adding to one took a lock and two memory allocations.
- **Trees and other choices take far less time and memory** in native code. When a program only builds, reads and drops a choice, its nodes have no header and no count: `Node(Tree, Tree)` takes 8 bytes, and a whole tree is freed at once. The tree program of the Benchmarks Game takes 0.4 s, where it took more than 10. A choice that is shared, printed, put in a list or record, or given to another thread is an ordinary object as before, and `IRIS_NO_COMPACT_CHOICES=1` makes all of them ordinary. Building and freeing one of those takes 46 ns where it took about 90.
- **Freeing a long chain needs no deep stack.** A native program ended with E0408 when it dropped records, options or choices that hold each other more than about 10,000 deep.
- **Loops over lists that carry a whole number from pass to pass,** a sum or a carry, are worked on several places at a time when they use `wrapping_add` and its relatives.
- **A `list<u8>` takes one byte for each element** in native code, where it took 72, and `std.buffer` reads and writes such lists as they are: `input_bytes`, `output_bytes`, `bytes_of_text` and `text_of_bytes`. See the [reference](stdlib-reference.md#buffer).
- **Lists of numbers stay compact.** `list_slice`, `list_concat`, `clone`, `list_sort`, `list_reverse`, `pop`, `list_contains`, `==`, printing and others turned the whole list into boxed values, which took many times the memory and made everything after it slower.
- **Regular expressions search long texts faster** in native code: 10 MB take 13 ms where they took 122. From about 1 MB on, `regex_find_all` and `regex_replace_all` use several threads: replacing 3.5 million matches in 50 MB takes 20 ms. The matches are the same, and still no pattern can make a search hang.
- **`eprintln` writes to standard error,** as the editor says. It wrote to standard output.
- **Sorting puts NaN after every number,** on both backends. Before, its place, and that of the numbers around it, differed between the two.
- **IRIS warns about an LLVM that is too old.** It is made for LLVM 23.1.1; with 20.1.8 on Windows three test programs crashed. `iris setup` installs the right one, and `IRIS_ALLOW_OLD_LLVM=1` accepts another.
- **Files on Windows are replaced even when someone has them open for a moment.** `std.kv` and other complete writes failed when a search index, an editor or a virus check was reading the old file. IRIS tries again for about two seconds now; the old file was never damaged.
- **The install command in the README works.** It named a branch that does not exist, so it ended with "404". The documents have [an index](README.md) now; reviews of earlier versions are in `docs/history` and essays in `docs/research`.
- **Linux packages are built on Ubuntu 22.04** and need glibc 2.35 or newer. Built on GitHub's newest Ubuntu they would not have started on 24.04.
- **`iris evolve-serve --live-sandbox` keeps its workers on Linux.** After an upgrade the new worker was ended with the request that had started it.
- **Models in ONNX run in the interpreter on Linux and macOS** too, not only on Windows. It stopped with E0405.
- **`ffi_open("../lib/..")` works in the interpreter too,** as in native code, unless a security policy is in force.
- **Several threads can use one database on every system.** On macOS a native program could crash, because the SQLite there leaves the locking to its callers. On all systems `db_error()` could give a thread the error of another one. Two threads that opened their first database at the same moment could also crash.
- **`process_usage()` gives a peak that is never below the memory in use,** also on Linux.
- **`std.bigint` is new:** whole numbers of any size, with `+`, `-`, `*`, `/` and `<`, powers, the greatest common divisor and the square root. See the [reference](stdlib-reference.md#bigint).
- **`atomic` holds every type of number,** and `atomic_add` stops with E0409 when a sum does not fit.
- **Line charts have axes:** grid lines at round values, x values, and `x_label` for their name.
- **Errors in short loops have a line again.** In native code, an index out of bounds in a loop that the compiler had unrolled was reported without its position.
- **What a file gets through `pub bring` comes before the built-ins at any depth.** When a brought file called a function that reached it through two or more `pub bring`s, a built-in of the same name was meant instead: a call with a different number of arguments was refused (E0109), and one with the same number called the built-in without a word. If several files offer the name, the nearest one is meant, then the one brought first; it was the one with the longest file name. **This changes results** where a program got the built-in by mistake: with `std.ais` passed on, `clamp` is that module's, which leaves NaN as it is. To keep the built-in, bring the file with the other function without `pub` ([related](known-issues.md), #327).
- **Files can be moved, replaced and deleted with `std.fs`:** `move_file` never overwrites, `replace_file` does it in one step, and `delete_file` says why a file is still there. (The built-in `remove_file` only answers `false`.)
- **The time zone of the computer** is known to `std.time`: `local_now`, `local_datetime`, `zone_minutes` with summer time, and `format_zone`. Before, there was only UTC.
- **`impl Ord` needs only `lt`.** `a > b`, `a <= b` and `a >= b` were refused with "has no order", although `a < b` worked.
- **No false effect warning for a part of a tuple.** A function that ended in `pair().0` was said to have no right to the effects of `pair`.
- **An f-string that ends inside its braces says so.** `f"{join(names, ", ")}"` gave an error about a missing `;` further on, and `f"{x"` was accepted.
- **What a pattern or a loop finds through `&mut` can be changed.** `if let some(s) = &mut newest { s.offset = 0.5 }`, the same in `when` and `while let`, and `for s in &mut sensors { s.offset = 0.5 }` changed a copy that was then thrown away, without a word. The change reaches the value now, also for numbers and texts (`*n = 5`), nested patterns, and when the name is lent to a function. So does the one in `f(&mut (*p).part)`. **This changes results** where a program relied on that by mistake. A closure or a thread that uses a name changed this way is refused (E0128). See [the book](BOOK.md) and [issue 329](known-issues.md).
- **A function or method that gets a variable of the top level with `&mut` changes it.** With `var n: i64 = 1` at the top of a file, `more(&mut n)` and, for a record, `p.grow(5)` changed a copy that was then thrown away, without a word: only lists and maps kept the change, and fields and elements lost it too. **This changes results** where a program relied on that by mistake. `val r = &mut n` of such a variable is refused (E0128): use the variable itself. Several threads that change one through `&mut` are found now (E0108).
- **Compiling the same program again gives the same output,** also when a function reads several maps with a default (`map_get(m, "x") ?? 0`). The places on the stack for these values came in another order in each run of the compiler. What the programs do was never affected.

### Limits lifted, and faster record fields (2026-12-26)

- **Sorting follows `<`.** `list_sort`, `list_sorted`, `list_min` and `list_max` work on choices, tuples and records with `impl Ord`, and equal values keep their order. Tuples have `<`, `<=`, `>` and `>=`.
- **Maps give back keys of every type.** `map_keys`, `sorted_keys` and `map_entries` return record, choice, tuple and list keys. Number keys are listed by size, so 2 comes before 10; before, they were listed as text. Keys with a `drop` are still refused by `map_keys` (E0110).
- **Text follows Unicode 17.** `to_upper`, `to_lower`, `trim` and the functions of `std.string` built on them know every letter and every kind of white space, not only ASCII. `levenshtein_distance` and `hamming_distance` count characters. Padding and truncating still count bytes.
- **Less to write around:** `"\u{e9}"` escapes, decimal literals up to the largest `u64`, `type Pair[T] = (T, T)`, patterns in `for`, `[]` for an empty list, arrays passed to list functions that only read, a kept `val r = &mut h.n`, variables around a `handle` in its arms, and fixed arrays after an `await`.
- **More for calls into C and Python:** up to 24 arguments on both backends, and `py_call_json`, which passes and returns JSON. `datetime_format` knows 18 more codes, and `%%` gives one percent sign.
- **Threads can read the same list or map safely.** `list_slice`, `==` and others could give wrong elements, crash or hang when several passes of a `par for` used them on one list ([#328](known-issues.md)).
- **Program state changed by one thread while another may use it is refused (E0108);** it crashed. Use an `atomic`, a `mutex` or a channel.
- **A `par for` may write its own element of a number list:** `out[i] = input[i] * 2.0`.
- **`db_error()` and `sql_error()`** tell why a database call failed, and so an error from an empty result.
- **Lists and branches may mix generic records with other types** that share a trait, without a type written.
- **A closure ending in `println(..)` or another call fits where `|T| -> unit` is wanted.**
- **Gradients of longer programs:** native code records 33 million steps, 64 times as many as before. `grad_of` gives about 12 correct digits instead of 6.
- **Threads that still run when `main` ends** get one second on both backends, with jobs that have not started. Native code dropped those.
- **A brought file no longer sees the program's items (E0100).** It could use the program's functions, constants and types by their bare names, and then failed in every other program. Bring the item's file, or pass the item as an argument ([#226](known-issues.md)).
- **A name that two brought files export is pointed out (W0006).** It still means the one of the file brought first; `a.area` or `b.area` says which one you want.
- **`for some(x) in xs`** and other patterns in a `for` stop the program at an element that does not fit, as `val some(x) = ..` does; `some` was taken for a loop label.
- **A downloaded package can name only folders inside itself** as `path` dependencies.
- **`iris evolve-serve --min-improved-steps 0`** accepts an upgrade that does as well as the version it replaces, such as a rewrite. `iris evolve --manifest` has the option too.
- **`std.ais` world models stay stable:** the update keeps their variances positive by construction, not by repair afterwards.
- **Files that work alone also work when brought:** extension calls such as `4.twice()`, and methods using a built-in whose name the program has too ([#327](known-issues.md)).
- **A write to a captured copy is pointed out (W0005)** in closures, `spawn` blocks and `par for` ([#323](known-issues.md)).
- **Writing a record field is 2 to 14 times faster** in native code ([measurements](known-issues.md), #325).
- **Fixed, and silent before:** lost writes to a fixed array in a record, a closure that saw later writes to a captured array, `==` on changed lists giving the earlier answer, and a negative literal for a `u64`, which is now E0124.

### Two statements on one line, and faster lists (2026-12-26)

- **Two statements on one line need a `;` (E0005).** `val b = a & 3` compiled, and `b` was `a`: IRIS has no `&` between two values, and the rest of the line was read as another statement. The language reference already asked for the `;`. Write `band(a, 3)`, or put a `;` or a new line between the statements ([details](known-issues.md)).
- **Reading a list through a `&mut` parameter is much faster:** 20 million reads took 447 ms and take 12 ms.
- **The benchmarks were rebuilt.** [`benchmarks/official`](../benchmarks/official/README.md) compares IRIS with five languages and has two new programs, one of which shows where IRIS is slow. The numbers that [`benchmarks/adaptive`](../benchmarks/adaptive/README.md) reported before were not measured; please do not quote them. The three experiments are new and print what they measure.
- **The [book](BOOK.md) was checked against the compiler.** It explains how to install with Scoop and Homebrew, no longer claims operators `and`, `or` and `not`, and covers `std.telemetry` and the round tracker. A test now runs its examples.

### Correctness fixes that change accepted programs (2026-12-24)

- **Windows linker discovery.** A standalone LLVM installation on `PATH` could pass the Clang check while DLL builds reported a missing linker. Sandboxed workers could then fail at startup with `0xc0000135`. The compiler now looks for `ld.lld` in absolute directories on `PATH` after checking explicit and bundled locations. Both MinGW link paths prefer the static winpthread archive when available. Existing `IRIS_LD` overrides still take precedence.
- **Evaluation status.** In `--emit eval`, the CLI could mistake printed numbers or a numeric string for a failure code. Only integer entry results now set the exit code. For a failure status, return a nonzero integer from `main`. A `unit` entry no longer adds a blank line in native evaluation. See [the CLI regression cases](../tests/eval_status.rs).
- **Worker captures (E0373).** A `spawn` or `par for` worker could receive a task owned by another thread's scheduler and wait indefinitely. The compiler now rejects captures whose stored type exposes a task handle, including arrays of tasks. Create and await the task in the worker, then send its result through a channel. See [the worker example](../tests/test_async_tasks.iris) and [capture tests](../tests/async_await.rs).
- **Mutable operands.** The source checker now uses the stored value type for arithmetic, string concatenation and explicit dereferences of mutable references. Existing expressions such as `a + 1` for `a: &mut i64` need no changes.
- **Trait implementations (E0108, E0109 and E0101).** A missing method or mismatched signature could compile and then fail during dynamic dispatch. Implement every required method. Match the trait's parameter count, parameter types and return type. For example, if the trait declares `apply(self: &Self, n: i64) -> i64`, an implementation for `Add` should use `apply(self: &Add, n: i64) -> i64`.
- **Dotted calls (E0109 and E0110).** Calls through `dyn`, function fields and choice constructors could accept missing, extra or mistyped arguments. Supply the declared arguments and types. A callable field now takes precedence over an extension of the same name, so `job.apply(3)` calls the field. To call a free function such as `def apply(job: &Job, n: i64)`, write `apply(&job, 3)`. See [the regression tests](../tests/dotted_calls.rs).
- **Arguments to dynamic methods and choice variants.** Passing a record to a `dyn` parameter or an array to a list parameter could crash native code or fail at runtime in the interpreter. These calls now convert arguments using the declared parameter types. Native calls through function fields and choice payloads also use the trait's declared method order when the stored type carries only the trait name. See [the conversion examples](../tests/test_dotted_conversions.iris).
- **Constant patterns in imported modules.** A pattern such as `LIMIT` could match every input when the module name began with a lowercase letter. It now compares the input with the constant. Use a lowercase binding or `_` for a catch-all arm. See [patterns in imported modules](../tests/test_pattern_forms.iris).
- **Blocks used as values (E0119).** A block or `when` arm ending in a statement could supply zero or a leftover value. End the block with the desired expression without a trailing semicolon. For example, change `val x = { val y = 1 }` to `val x = { val y = 1; y }`. When using `if let` as a value, supply an `else` branch for the unmatched case.
- **Shared lists and destructors (E0507).** Removing a guard from a shallow copy such as `list_reverse(xs)` could run its destructor twice. Inserting a guard into that copy could skip its destructor. Read shared elements by index and make ownership changes on the original list. Lists of plain numbers still support these operations on shallow copies. See [ownership examples](../tests/ownership_lifetimes.rs).
- **Native list removal.** `list_remove` now returns the element with its original type and evaluates the index once. Previously, native code could return the wrong value for strings, floats, records, arrays and nested lists. See [typed removals](../tests/test_list_ops.iris) and [destructor order](../tests/memory_leaks.rs).
- **Directives inside comments and strings.** A line beginning with `#define` inside a block comment could silently change a later value. Directive-like lines in multiline strings could also change their contents or raise a preprocessor error. Move intentional directives outside comments and strings. The language server now follows active conditional branches for symbols and highlighting, and uses UTF-16 lengths for Unicode text.
- **Ownership of values with destructors (E0509 and E0597).** Moving an owned guard out of a record with its own `Drop` could leave the destructor without its field. Borrow the field with `look(&pair.first)` or transfer the whole record. A reference to a temporary guard made in one branch could outlive the guard. Bind the guard before the branch and borrow that binding, or return an owned value. Both codes now have `iris explain` entries. See [the rejected and corrected cases](../tests/ownership_lifetimes.rs).
- **Missing option cases (E0210).** A `when` with only a `some(x)` arm could compile even though it gave no result for `none`. Add a `none` arm that supplies an appropriate value or handles the error. See [the rejected example](../tests/test_option_non_exhaustive.iris) and [complete matches](../tests/test_option_result_exhaustiveness.iris).
- **Lost writes through callbacks (E0101).** A call such as `relay(&mut c, update)` could silently change a copy, including when `update` was a local alias for a function. For an in-place update, use `&mut Counter` in both the relay and the callback signature. For a working copy, pass a value and return the computed result. See [callback examples](../tests/diagnostics/ok_mut_ref_callbacks.iris).
- **Writes to temporary arrays (E0128).** An assignment such as `list_get(rows, 0)[1] += 4` used to discard the updated array when the operation returned a copy. Write `rows[0][1] += 4` to update the stored row, or bind the result to a variable to keep an independent copy. This applies to arrays with value semantics. [Nested lists remain shared](../tests/test_array_list_values.iris).

- **Names end with their block.** After `val g = 1; { val g = 2 }`, code outside the block used the inner `g`, in branches and loops too. It now uses the outer one. To change an outer variable from inside a block, declare it with `var` and assign to it: `x = x + 1`, not `val x = x + 1`. A `while` loop that only declares its condition's variable again would never end and is refused (E0112). See [scoping cases](../tests/cases/scopes.txt).
- **`defer` runs when its block ends.** A `defer` in a branch ran even when the branch was not taken, and one in a loop or a closure never ran. It now runs at the end of the block it is written in, on every way out, and only if it was reached. To run something when the function returns, write the `defer` in the function's outermost block. See [the examples](../tests/test_defer_scopes.iris).
- **Destructors run for every owned value.** `drop` ran only for a record bound directly to a name. It now also runs for values in lists, maps, fields, options, results, tuples, choices and `dyn` values, and for temporaries. Programs whose `drop` prints or releases something will do so more often. Limits: `drop` does not run for a value left in a channel, a mutex or a task that is never awaited, nor for program state at exit. See [drop order](../tests/cases/drop_order.txt).
- **Assignment, `send` and adding to a list or map move values that own something (E0382).** They made a second owner of the same value. Use the new place afterwards, or keep both with `.clone()`. See [moves](../tests/cases/borrows_and_moves.txt).
- **Private items of another file (E0100 and E0111).** An item without `pub` could still be used by writing its file, `helpers.limit()`, or through its type. Add `pub` to the definition. A file's own names now also come before the program's, so a brought file no longer picks up a function or constant of the same name from the file that brings it. In the standard library, the records `DataFrame`, `MinHeap`, `Set` and `Table` are now `pub`, because public functions take and return them. See [names across files](../tests/cases/names_across_files.txt).
- **More missing cases (E0210).** The check now covers records, tuples, lists, nested patterns, numbers and strings, and names a value that no arm matches. Add an arm for it or a `_` arm. An unknown capitalised name used as a whole pattern is E0100; it used to match everything. See [patterns](../tests/cases/patterns.txt).
- **Branches with different types (E0202 and E0208).** Such branches could print a pointer or crash. Give each branch the same type. Two records that implement one common trait become that `dyn` trait. A `list<Circle>` or `option<Circle>` is no longer accepted where `list<dyn Shape>` or `option<dyn Shape>` is wanted (E0110). Build it from the elements instead. See [branches](../tests/cases/branches.txt).
- **Fields of generic records (E0202).** With `record Pair[T] { a: T, b: T }`, `Pair { a: 1, b: "s" }` compiled and printed a pointer. Give every `T` the same type. A list whose element type nothing determines needs an annotation (E0207). See [generic records](../tests/cases/generic_records.txt).
- **Arguments of built-in functions (E0109 and E0110).** About 80 more built-ins check the number and types of their arguments. Convert the argument first, for example `log2(to_f64(n))`. See [built-in arguments](../tests/cases/builtin_arguments.txt).
- **Records that directly contain themselves (E0131).** These, and records that hold themselves in a list or an option, overflowed the compiler's stack. The second kind now works. Put a direct one in an `option` or a `list`. See [recursive records](../tests/cases/recursive_records.txt).
- **Trait methods that take or return `Self` (E0117).** Calling one through `dyn` could read the wrong type. Call it on the record itself.
- **Binary form of a compiled module.** For users of the Rust library: `serialize_module` now writes version 2, which includes record, choice and trait definitions. `deserialize_module` refuses version 1. Write the module again from its source.

- **Effect handlers (E0209, E0110, E0202 and E0507).** The arms of `handle { .. } with { .. }` were not type-checked, and a handler stayed in force after `return`, `break` or an error left its block. An arm must now give the type its operation declares, for example `echo(s) => to_str(7)` for `extern def echo(s: str) -> str`. Handlers end with their block. An operation performed in an arm goes to the handlers outside that block; it used to call the same arm again. An arm cannot give away a value with a destructor that its caller passed; return a new one. See [handler cases](../tests/cases/handlers.txt).
- **Built-in names that nothing implements (E0100).** `time_ms`, `random_i64`, `random_f64`, `eprint` and `assert_eq` passed `iris check` but could not be built. Use `now_ms` from `std.time`, `random_range(lo, hi)`, `random()`, `eprintln`, and `assert` or `assert_eq` from `std.testing`.

- **Integers other than `i64` (E0409).** `+ - * / %`, negation, `abs` and `pow` now stop when the result does not fit the type. Before, `5 - 6` in `u64` printed `-1`, and most `u8` and `i8` arithmetic did not build. Where a value should wrap, use `wrapping_add`, `wrapping_sub` or `wrapping_mul`, which now wrap at the width of the type. `u64` and `usize` now print and compare as unsigned numbers. See [number cases](../tests/cases/numbers.txt).
- **Numbers their type cannot hold (E0124).** `val a: u8 = 256` was accepted or failed to build. Use a wider type, or write the bits you want with `256 to u8`.
- **The declared type of a constant (E0202).** It was not read: `const NAME: str = 3` compiled, a `const` of type `f32` was an `f64` and one of type `i32` an `i64`. Constants now have their declared type. Where an `i32` constant is used with an `i64`, declare it `i64` or convert it with `to i64`.
- **Casts.** `2 to bool` was `false` in native code; every number but 0 is `true` now. `x to T` for something other than a number is E0202. Use `to_str`, `parse_i64` or `parse_f64` for text.
- **Operators a type does not have (E0202).** `true + false` printed `true` and `<` on two lists printed `false` in native code; the interpreter stopped. `==` on functions and channels compared addresses. `iris check` refuses these now. Compare the parts that matter, for example a field or `len(xs)`. See [operator cases](../tests/cases/operators.txt).
- **Annotations on built-in results (E0202).** `val s: str = args()` compiled and held a list. Annotate the type the built-in returns, or leave the annotation out. See [annotation cases](../tests/cases/annotations.txt).
- **More built-in arguments (E0110 and E0202).** `panic(3)`, `list_mean` of strings, `sparsify` of anything but numbers, and `list_insert` or `list_concat` with elements of another type are refused. They failed to build, or stopped when they ran. Write `panic(to_str(code))`, or convert the elements first.
- **Type aliases (E0103 and E0111).** An alias is now the same type as the one it names, so aliases of records have fields and methods. An alias that names itself or an unknown type was accepted and is an error now. Correct or remove it. An alias of another file needs `pub`. See [alias cases](../tests/cases/type_aliases.txt).
- **Two arms for one operation (E0102).** A handler with two arms for `ask` used the first. Remove the one that never ran.
- **Failing threads.** In the interpreter, as in native code, the first thread that fails ends the program with exit code 101. Return a `result` through a channel to handle the failure instead.
- **SQLite.** `db_exec_params` and `db_query_params` now fail when the number of values differs from the number of `?`, and when the text holds more than one statement; the rest was silently left out before. Give one value for each `?`, and one call for each statement. In native code, `i32`, `f32` and `bool` values are stored as numbers instead of text, and `REAL` columns are read with all their digits. A closed database handle fails instead of crashing. See [database cases](../tests/cases/databases.txt).
- **Exit codes.** `iris --emit eval` now ends with the code the program gave to `exit`. A native program that called `exit(3)` was reported as a failure with code 1.

- **Short loops with a step other than one.** `while i < 6 { println(i); i = i + 2 }` ran six passes and printed 0 to 5, on both backends. Loops now run the passes that are written, and an effect in the condition runs on each pass. No change to the source is needed, but results computed by such loops may differ. See [loop cases](../tests/cases/loops.txt).
- **`arange` and `linspace`.** `arange(0, 10, 1)` had 11 elements and now has 10. It works downwards, and a step of 0 is E0406; it never ended before. If you relied on the extra element, raise the end by one step.
- **Regular expressions (E0406).** A pattern that is not valid, such as `(ab` or `*a`, stops the program and says why; it used to match something else. `{` and `}` with numbers between them are a repetition now, so write `a\\{2\\}` for the plain characters. A match is made of characters instead of bytes. No pattern takes endlessly long. See [regular expression cases](../tests/cases/regular_expressions.txt).
- **`json_stringify` (E0202).** Nested lists, numbers in tuples and records were written as `null` or crashed. A choice without a payload is `{"tag":"Name","fields":[]}` now; it was `0`. A channel or a function inside the value is refused. Write what it holds instead. See [JSON cases](../tests/cases/json_text.txt).
- **Payloads with a destructor (E0382 and E0507).** After an arm gives away a part of a variable, matching the variable again and using that part is E0382. It read a value that was already dropped. Match once, or give the variable a new value first. A guard that changes such a part, or lends it with `&mut`, is E0507. Move the change into the arm. See [payload cases](../tests/cases/changed_payloads.txt).
- **Elements with a destructor in a loop (E0507).** `for t in guards { t.id = 5 }` is refused, because the list still owns `t`. Write `guards[i].id = 5`. See [element cases](../tests/cases/changed_elements.txt).
- **Writes through `&mut` in workers, handlers, closures and loops.** `bump(&mut n)` changed a copy that nothing read when `n` was declared or captured in the body of a `spawn` or `par for`, in a handler's arm or in a closure, or was the variable of a loop. The body sees the new value now. The variable outside keeps its own.
- **Closures always copy what they use.** A closure shared a variable that was also lent with `&mut`, so calls changed each other's result. Each call now starts from the copy made when the closure was. To keep a count between calls, use program state, or pass a `&mut` parameter. See [variables lent with `&mut`](../tests/cases/lent_variables.txt).
- **Drop order of payloads.** A part that an arm changes, lends or gives away is dropped where the arm ends. Some were dropped earlier, and some never. [Memory management](memory-management.md#3-deterministic-raii-drop-and-affine-ownership) lists the order.
- **Gradients (E0132 and E0202).** `backward` and `grad` now follow values instead of names of variables. Gradients through helpers with a loop or an early `return`, through branches and through loop variables that start as plain numbers were wrong and may differ now. A number that went through a list, a record, an option, program state or rounding is E0132. Keep it in a variable up to the loss. `tape(x)` marks only the value it returns: after `val t = tape(x)`, compute with `t`, not with `x`. `pow`, `min`, `max` and `clamp` of a `grad` value are E0202. See [gradient cases](../tests/cases/gradients.txt).
- **`val (a, b) = ..` needs a name for each part (E0125).** `val (a, b) = (1, 2, 3)` ignored the 3. Write `_` for a part that is not needed. The same holds for `for (a, b) in xs`. A list on the right-hand side is E0124; it stopped the compiler with an internal error.
- **`for (a, b) in xs` leaves the list as it is.** The list could not be used after the loop. The loop also accepts fixed arrays now. See [tuples and records taken apart](../tests/cases/taken_apart.txt).
- **`select` arms (E0124).** An arm that waits on something other than a channel, as `v = recv(c) => ..` does, is refused with that reason. Write `v = c => ..`.
- **`str_reverse` and `split(s, "")` keep characters whole.** Native code worked on bytes, so `é` came apart. To work on bytes, use `str_bytes(s)`. See [text cases](../tests/cases/text.txt).
- **Programs that were refused by mistake.** Accepted now: giving away a part of each element in a loop (`if let some(p) = o { eat(p) }`), changing a value on one way and giving it away on the other, using a variable lent with `&mut` after an `await`, a loop variable with the name of an outer variable in a nested loop, and an empty body after a name (`if done { }`).

Details and limits are in [known issues #218 to #268 and #270](known-issues.md).

### Library corrections that change results (2026-12-25)

- **`std.ais` treats a missing reading as unsafe (E0406).** A reading that was missing or not a number counted as safe. The self model now reports `critical`, and a safety rule on such a value fails. Give every variable a reading before the first step. A rule on a variable that the state does not have stops the program. Correct its index. See [the cases](../tests/cases/autonomy.txt).
- **Tensors of different sizes, and elements outside a shape (E0403).** `tensor_add` ignored what one tensor had more, and `tensor_get` gave another element. Make the shapes equal, and check an index that comes from input.
- **`tensor_attention`** weighs with a softmax. With one token, as before, the result is now `v`. It was `v` times `exp(score)`.
- **`r2_score`** is 0 when all targets are equal and the prediction is not exact. It was 1. Scaling keeps columns of very small numbers, which became zeros.
- **`adaptive_predict_with_uncertainty`** takes the variance from the recorded errors. Record at least two with `adaptive_observe` or `adaptive_record_error`; before that the confidence is 0.
- **Failed training steps and model runs.** `model_session_train_step` could give a loss of 0, and `model_session_run` an empty answer, as `ok`. Both give an error now. `pytorch_train_step` gives `NaN`.
- **`read_text` refuses a file with a zero byte.** It gave the part before that byte. Use `file_read_bytes`.
- **`file_open` refuses a mode it does not know.** `rw` emptied the file. Use `r+` to read and write.
- **`kv_set` refuses what the file cannot hold.** A key with `=` or a line break, or a value with a line break, was reported as kept and could not be read again. Use `kv_open` and `kv_put` for such values.
- **HTTP answers that break off are errors.** `http_send` gave what had arrived as a complete answer. Handle the `err`. `http_get` gives `""`.
- **More effects on network functions (E0309 under `--strict-effects`).** The timeouts of `tcp_connect_async`, `tcp_read_async`, `tcp_write_async`, `http_send_async`, `http_fetch_async` and `http_post_async` use the clock and the task list. Add `thread` and `time` to a caller that lists its effects. `ws_send_text`, `ws_send_binary`, `ws_send_ping` and `ws_send_pong` draw their mask at random and need `random`.
- **HTTPS on Linux and macOS checks the certificate.** A server with a certificate that the system does not trust is refused. Add its authority to the system, or name it in `SSL_CERT_FILE`.
- **Sandbox rules follow links.** A path through a link counts as the place it leads to. Allow that place if the program may use it. Without a policy, `..` and device names such as `COM3` are accepted now.
- **`--sandbox` and `--strict-effects` hold for every command.** `iris test`, `iris bench`, `iris check` and `iris watch` ignored one or both. A test that needs the network, files or a process fails under `iris test --sandbox`. See [known issues #289 and #290](known-issues.md).
- **`--strict-effects` checks methods too, and has its own error codes.** A method with effects needs an `effect` clause that covers its body. E0301, E0302 and E0303 are E0307, E0308 and E0309 for effects. Change scripts that look for the old codes. `http_serve_keepalive` and `http_serve_tls` add `throw`.
- **`uuid()` is random.** Programs started in the same second got the same IDs. Replace IDs that had to be unique. `random_bytes_hex` stops on a negative count, and gives all the bytes above 1 MiB.
- **`json_encode` escapes its text, and `hex_decode` and `base64_decode` give `""` for text that is not valid.** Remove your own escaping before `json_encode`.
- **`copy_file` copies every byte.** In native code it lengthened line ends and stopped at a zero byte.
- **`std.csv` follows RFC 4180.** Fields with commas, quotes or line breaks are written in quotes. A row written by an older version reads the same if no field had one of these.
- **`lib_open` gives 0 for a missing library** on both backends. The interpreter gave -1.
- **Limits of `iris evolve`.** `max_interpreter_steps` counts the whole run of a candidate, not each call. Raise it if a correct candidate is now refused.

- **`read_key` gives -1 at the end of the input.** The interpreter gave 0, and native programs on Windows waited for the keyboard even when the input was a pipe. `term_rows` and `term_cols` give 24 and 80 when the output is no terminal.

- **`iris pkg` refuses names and git addresses that could do harm.** A package could delete a folder outside the project or run a command during an install. Use letters, digits, `-`, `_` and `.` in the names of dependencies. See [known issue #297](known-issues.md).
- **`iris pkg install --locked` works after the repository has new commits, and on another machine.** `rev` takes any commit. Run `iris pkg install` once to write a lock file with the new checksums; the old ones hold only where they were made.
- **`iris install` is `iris pkg install`.** It was a separate installer that read only `name = "URL"` and wrote to `iris_packages`. Packages go to `.iris/deps` now, with an `iris.lock`. You can delete an old `iris_packages` folder afterwards if `iris install URL` did not make it.
- **`iris pkg add` and `iris pkg remove` keep the rest of `iris.toml`.** They removed comments and sections that they did not know.
- **`iris build app.iris -o app` writes `app.exe` on Windows.** It wrote `app`, which Windows does not start. A name with an extension stays as it is.
- **`-o` cannot name the source file.** `iris build app.iris -o app.iris` replaced the source with the binary.
- **`iris bundle` does not delete other files.** `-o` and `--install-dir` take a folder that is new, empty, or an earlier bundle of the same app. Choose another folder if yours has something else in it.
- **`iris bundle`, `iris upgrade` and the packages for Linux and macOS include the libraries for TLS sockets and `std.evolve`.** An app that uses them no longer needs a separate copy.

- **`iris run` prints the result of `main` as text on both backends.** A list, record, option or map came out as raw memory in native code. A `main` that returns a function or a channel prints nothing for it.
- **`iris repl` runs each input once.** It ran the whole session again for each line, so `random()` changed and `push` did not last. Variables keep their values now.
- **`iris profile` measures time, not calls.** Numbers from older versions cannot be compared with new ones. It also passes on the exit status of the program.
- **`i16` and `u16` are unknown types (E0111).** They were accepted by mistake. Write `i32` or `u32`.
- **`iris` ends with status 141 when the program that reads its output closes it.** It printed an internal error.
- **`iris bundle` stops when the file it is given does not exist or `iris.toml` is not valid.** It bundled another file instead.
- **Compiling takes much less memory.** A program with a user interface took up to 2 GB and now takes about 300 MB, in less than half the time. No change to the source is needed.
- **The same source gives the same output.** Generic functions over containers could come out in another order in each build.

- **`json_stringify` writes names.** A record is `{"name":"Ada","age":36}`; it was `{"0":"Ada","1":36}`. A choice is `{"tag":"Circle","fields":[2.0]}`; `tag` was a number. Change code that reads the old form, such as `json_query(text, "0")`, and convert saved files.
- **TensorFlow inputs and outputs go by name.** `tf_run_multi` takes the inputs in the order of their names in the model's signature, and gives all outputs in that order. Check the order if your model has several. A wrong number of inputs is refused.
- **LibTorch models run in evaluation mode.** Dropout and similar layers work only during `pytorch_train_step`. That step refuses a target whose shape differs from the output; give it the same shape.
- **An installed ONNX Runtime is used before the old one of Windows.** Results may differ slightly between the versions. Programs with a user interface do the same.
- **Opening a camera no longer starts a model that finds people.** It starts when a program first asks for people in the picture, so that first call takes longer.
- **Libraries from `iris build --shared` may be called from several threads.** Calls at the same time could corrupt memory. Build your library again.

Details and limits are in [known issues #271 to #318](known-issues.md).

### Building IRIS (2026-12-25)

- **Building IRIS from source needs Rust 1.88.** The manifest said 1.75, but the libraries that IRIS uses had needed 1.88 before. Run `rustup update`. The installers are not affected.

### Learning, planning and device modules (2026-12-25)

These modules are an exception to the feature freeze, recorded in [the stability policy](STABILITY.md#exception-for-thirteen-library-modules-2026-12-25). Existing functions keep their names and signatures. The [library reference](stdlib-reference.md) has an example, the source and the limits of each part.

- **`std.nn`, `std.tensor`**: layered networks with checked gradients, AdamW, saving and loading, batched matrix products, broadcasting and attention over many tokens.
- **`std.rl`**: double deep Q-learning, prioritized replay, and policy learning with PPO and generalized advantages.
- **`std.ml`**: decision trees, random forests, gradient boosting, k-means++, principal components and measures such as AUC.
- **`std.ais`**: planning over several steps with hidden states, smoothing of past states and learning of the model.
- **`std.uncertainty`**: Kalman filters, Gaussian processes, conformal intervals and calibration.
- **`std.meta_learning`, `std.evolve`**: MAML, Reptile, CMA-ES and a search for programs that must pass tests before they are kept.
- **`std.meta`, `std.reflect`**: reports on a program's functions, replacing a function by name, and running source with a limit and without any effects.
- **`std.kv`**: a store that adds each change to its file and notices damage.
- **`std.serial`, `std.ros2`**: packets with a check value and repeated requests, quaternions, transforms and a guard for drive commands. **These have not run on hardware.**

### Language server (2026-12-24)

- **Rename and find references follow the meaning of a name.** They went by spelling and changed other functions, comments and strings.
- **Type hints show the type the checker found.** They showed `: inferred` for almost every binding.
- **Go to definition, hover and completion know the scope of local names,** and the names that patterns bind.

Limits are in [known issue #269](known-issues.md).

### Accepted since the fixes above (2026-12-24)

For [final stabilization](STABILITY.md#final-stabilization), retain corrections to existing behavior. Defer the additional syntax and semantics below from the 1.1 compatibility guarantee. The candidate still accepts them, so this decision leaves existing source code and the frozen inventories unchanged.

| Area | Retain as corrections | Defer from the stable guarantee |
| --- | --- | --- |
| Patterns | Match imported constants by their value. | Character, float-range and negative patterns, name-binding alternatives, list patterns on arrays, tuple patterns such as `(a, b)` on a record, and refutable `val some(x) = …` with E0406. Use an explicit `when` with a fallback for refutable bindings. |
| Methods | Validate arguments, return types and dispatch of existing methods. | Generic implementations such as `impl[T] Trait for Box<T>` and `impl Box[T]`, method type parameters, `Self` results and bodies, and type-qualified calls such as `Type.make(…)`. |
| Functions | Check existing callable fields against their declared signatures. | Invoking closures stored in state or constants and using a module member such as `lib.twice` as a function value. Use a named function or a direct call. |
| Names | Preserve ordinary aliases in type positions. | Construction and matching through aliases such as `Q { x: 3 }` and `C.Red`. Use the original type name. |
| Numbers | Accept `-9223372036854775808`, the representable lower bound of `i64`. | Implicit sibling-argument typing for plain numbers in `pow`, `clamp`, `band`, `bor`, `bxor`, `shl`, `shr` and `wrapping_*`. Use an explicitly typed binding. |

Any deferred form needs a specification, positive and negative tests, backend agreement and a compatibility review before promotion to a supported feature.

### UI text formatting (2026-12-22)

- The new `std.ui_text` module and the `std.ui` widgets `ui_latex`, `ui_markdown`, `ui_rich_text` and `ui_formatted_label` support [formatted labels](stdlib-reference.md#ui-text-formatting) in native windows and SVG exports. The Editors page in Component Lab previews equations as you type.
- The rich editor can apply strikethrough, superscript and subscript, clear formatting and undo these changes. Consumers that inspect style masks should test the underline bit (4) individually.
- This addition extends the RC6 standard library inventory during stabilization. `UiTree` gains a defaulted `text_layouts` field at the end. Existing constructors continue to work. Custom tree copies should carry the field along with the other data tables. The inventory also records the existing defaulted `UiButtonLayout.label_align` field used by native and SVG buttons.

### Correctness fixes that change accepted programs (2026-12-22)

Details and limits in [known issues #148–#152](known-issues.md).

- **`f(a)(b)` calls the value `f(a)` returns.** Before, the `(b)` on the same line was parsed as a separate statement, so `val r = pick(true)(7)` bound the closure and discarded the call; elsewhere it was a parse error. *Migration:* none expected. Code that relied on `expr (x)` being two statements on one line needs a `;` or a line break between them; a `(` that starts a line still begins a new expression.
- **A closure called with the wrong number of arguments is error E0109.** Before, `f(2, 3)` on a one-parameter closure compiled and ran with the `3` dropped. *Migration:* pass exactly the closure's parameters.
- **A constant can use any other constant**, declared before or after it. Before, each function lowered the constants in name order, so `const A: i64 = B + 1` failed with "cannot find `B`" whatever the declaration order. Programs that compiled before lower their constants in the same order as before (by construction; not compared against an older build). Constants that use each other in a circle are error E0103; a local in an initialiser that shares a constant's name is not a use of it.
- **`static_assert(cond, message?)` and `const_assert` work in source.** The VS Code extension already offered them, but a call failed with E0100 ("cannot find"): only the compile-time evaluator's unit test knew them. The condition is checked when the program compiles; a false one, or one only known at run time, is the new error **E0130**; nothing runs. They go inside a function. *Freeze inventory:* this adds the completions `static_assert` and `const_assert` and `iris explain E0130` to [rc6-language.txt](rc6-language.txt).
- **The compile-time evaluator computes what the program computes.** A `return` inside an `if` or a loop now leaves the function, an assignment inside an `if` reaches the variable outside it, a block's bindings end with it, and a called `const def` no longer sees its caller's locals. Before, `static_assert` would have reported wrong answers for such `const def`s; until now the evaluator was used only for `[T; N]` lengths.

## 1.1.0-rc6, the local candidate of 18 December 2026

### Compatibility, performance and installation

- The compiler and language packages now report `1.1.0-rc6`. Python packages use `1.1.0rc6`.
- **Migration for existing projects** — Change an exact `stats` pin from `0.1.0` to `0.1.1`, run `iris pkg update stats` and refresh any vendored sources. The older implementation reuses a moved list in `variance_f64`.
- Registry updates stage and parse a replacement before switching a dependency to the new source tree. A bad checksum or unreadable archive leaves the previous installation of that dependency available.
- Native integer and floating-point lists append directly when the backing array has room and no transaction is active. Nested rollback tests cover both types across growth boundaries.
- Windows installs stage the compiler, companion libraries and any bundled toolchain. A failed binary replacement rolls back those changes. Recovery files stay in the staging directory if restoration fails.
- See the [RC6 verification guide](rc6-verification.md) for native execution, archive tests and the limits of cross-platform checks.

### Ownership and concurrent memory management

- **Breaking change** — [affine ownership](memory-management.md) now applies to all user programs. The CLI accepts `--strict-ownership` for compatibility. Environment variables and the legacy compiler setter cannot disable move checks. Use a shared borrow for reads, a mutable borrow for in-place updates, or an explicit clone for an independent copy.
- The borrow checker tracks references returned by helpers, rejects overlapping mutable arguments, and reports `E0515` for references escaping local storage. Store owned values in records and borrow fields during an operation.
- The bundled registry adds `stats` 0.1.1 with borrowed input lists. Existing 0.1.0 archives retain their original checksum.
- Parallel loops reject writes through captured helpers and closures. The native runtime coordinates worker submission with cycle collection and zero-reference sweeps.
- [Windows compiler fuzzing](../fuzz/README.md) covers the lexer, parser, lowerer and compiler passes through IR emission. The [runtime checks](memory-management.md#7-running-the-checks) now exercise collection during parallel work.

### Added

- **Rich DWARF debug types, native `attach`, and Windows GDB DAP stability:** `iris build -g` now emits entry-block `alloca` + `@llvm.dbg.declare` slots for locals (keeping `val`/`var` bindings alive on the stack) and DWARF composite/derived type metadata for `str`, `record` structs, `enum` variants, fixed scalar arrays, `option`, `result`, `tuple`, `list`, and `map` (with `ptr` fallback). `iris dap` supports native `"attach"` (`processId`/`pid` or `"target"`), forwards `stepBack`/`reverseContinue` when the native adapter advertises `supportsStepBack`, fixes the Windows GDB 17.1 DAP `setBreakpoints` timeout in `dap_native`, and targets LLVM 23.1.1.
- **`iris doctor` native debugger probe:** `iris doctor` reuses `dap_native`'s adapter lookup (`IRIS_NATIVE_DAP`, GDB 14+, or LLVM 23 `lldb-dap` with Windows Python DLL diagnostics).

- **Nine placeholder features made real** (details and limits in [known issues #120–#132](known-issues.md)):
  - **Tensor indexing natively.** `t[i, j, ...]` and flat `t[k]` at any rank, bounds-checked with E0403 on both backends; native `t[i]` used to read the tensor's header and `t[i, j]` returned NULL. Interpreter tensors now share storage like native ones.
  - **`--simd`.** Element-wise `par for` bodies get explicit vector kernels (AVX2/FMA on x86-64, NEON, wasm simd128) that keep every check the scalar code makes; a failing iteration is reported exactly as the scalar build reports it. Bit-identical results; a 4M-element `f32` loop ran 37× faster than scalar on the test machine. `--emit simd` output used to be rejected by LLVM.
  - **`--gpu cuda`.** Device-code `par for` loops compile to PTX (clang's NVPTX backend, libdevice for transcendental functions) and run through the CUDA driver API, with the CPU's error semantics (new code E0410 when no GPU or driver is available). Device code is tested by compiling it for the CPU and checking values and error records; **not yet run on an NVIDIA GPU**.
  - **`--pgo-generate` / `--pgo-use FILE`.** Instrumented builds count every block into `iris.profile` (accumulating across runs, also on a runtime error); optimised builds apply measured branch weights, entry counts, a profile summary and `cold`. The old PGO path counted nothing and stamped fixed weights.
  - **Python extensions that build.** `--emit python-ext -o NAME.pyd|.so` compiles and links the module; lists, maps, tuples, options, results, records, choices, tensors and arrays convert both ways, calls release the GIL, and a runtime error raises `NAME.IrisError` instead of ending Python.
  - **`iris service-daemon` is a real proxy.** It fronts an HTTP service (`--upstream`, `--listen`), measures p99, errors and load each interval, and switches between forwarding, shedding, serving from cache and throttling by measured outcome. It used to replay a fixed schedule. Plain HTTP/1.1 only, no TLS.
  - **ONNX and TensorRT.** Binary ONNX output now passes the ONNX checker and matches numpy under ONNX Runtime (layers carry initializers, from `--weights FILE` or seeded Glorot); `-o` writes bytes, not hex. `--emit tensorrt` builds a serialized engine with `trtexec`; not yet run where TensorRT is installed.
  - **A package registry.** The default registry is `registry/` in this repository (it was `example.com`); `iris pkg publish`, `iris pkg search` and `iris pkg serve` added; a registry can be a directory, `file://` or HTTP.
  - **`iris upgrade`** downloads this target's release archive from Eclipse-Softworks/IRIS, verifies its SHA-256 digest, extracts the executable from `.zip` or `.tar.gz` and orders pre-releases correctly.
- **The backends agree on more scalar operations** (#122): `f32` `pow`/`min`/`max`/`sign` build natively, NaN `!=` is true, shifts are taken modulo the width, the IR's `floordiv` floors on both backends, `bool` and unsigned values convert to floats correctly, float-to-int saturates, `sign(0.0)` is `0`.
- **A `par for` worker's runtime error names its own line** (#123): the error position is per thread.
- **Tensor `+ - * /` and `reshape` on mismatched sizes stop with E0404** natively instead of returning NULL (#132).
- **The preprocessor does what the BOOK said** (#133): `#if` compares values with C's grammar and precedence, a valued `#define` substitutes its value (on tokens, positions kept), nesting is correct, the predefined symbols follow `--target` and `-g`, and `-D NAME[=VALUE]` defines one.
- **`--emit onnx` is the real model in protobuf text format** (#135), equal to `--emit onnx-binary`'s once parsed; it was a sketch with no weights.
- **WebAssembly builds work again** (#136): the runtime compiles for `wasm32-wasip1` and the module runs (checked under Node's WASI); a program that reaches the network on WASI preview 1 is error E0303 naming each call.
- **Lists index with `[]`** (#137): `xs[i]` and `xs[i] = v` are bounds-checked list operations; `x[i] op= v` applies the operator (it stored `v`); string `+=` concatenates on variables, fields and elements; native `char_at` counts characters like the interpreter; `[]` on a string or map is E0124 with the function to use.
- Removed: the runtime's `iris_call_closure`/`iris_dyn_call` and `inference::StubBackend`, stubs nothing called (#134).
- **The source type checker is the type checker** (type-system milestones 4 and 5, #138): its errors are reported whether or not lowering accepts the program, with lowering's fixes, and lowering takes its types, leaving no value untyped (0 of the corpus's values, from 274). Newly rejected: `?` in a function that returns no result, `?`s with different error types in one `try`, lists of mixed types, `concat` with a non-string.
- **`std.ais` v3: active inference, learning and safety that compose.** Discrete active inference with exact Bayesian filtering, expected free energy computed from the model over multi-step policies (risk, ambiguity, information gain, utility, novelty), a policy posterior with precision, and Dirichlet learning of the likelihood and transitions (`Pomdp`, `AifAgent`). An online world model (`LinearModel`, recursive least squares with forgetting and a bounded covariance) and `viability_choose`, which keeps a predicted trajectory viable and breaks ties toward what the model is unsure of. A `SafetyPolicy` whose rules depend on the state (`safety_forbid_when`, `safety_require_when`) and on the model's predictions (`safety_keep_within`), with an audit trail; `aif_decide_permitted` plans only among permitted actions. `Autopilot` composes model learning, safety and viability; `software_governor_step` closes the governor's loop; `ewc_consolidate` and `ewc_penalty_grad` make EWC usable; models save and load (`pomdp_save`, `linear_model_save`). Each is demonstrated with assertions, on both backends: in the T-maze an agent that values information takes the rewarded arm 100 times in 100, one that weighs only reward 53 (`tests/test_ais_tmaze.iris`); learned likelihoods and transitions converge to the world's within 0.05, and the novelty drive covers an unexplored corridor in 5 steps, the minimum, where a random walk takes 37 (`test_ais_learning.iris`); an autopilot that starts knowing nothing keeps a tank in its band for 280 of 280 steps through a heat wave a thermostat does not survive (`test_ais_world_model.iris`); EWC keeps a first task's loss at 0.011 where plain training forgets it to 2.04 (`test_ais_ewc.iris`). `tests/ais_reference/reference.py` computes the same quantities independently, from their textbook definitions, and `test_ais_reference.iris` matches it to 1e-9. Examples: `examples/08_ais/active_inference.iris`, `examples/08_ais/autopilot.iris`.
- **Runtime errors that say what and where, the same on both backends.** A native program used to report a failed index as `iris: list index 5 out of bounds` with no position -- or not at all: an access violation, a wrong answer from a division by zero, a silent wrap on overflow, a silent death on stack overflow. Now both backends stop with exit code 101 and one diagnostic: the code (E0402 division by zero, E0403 index, E0406 panic, E0408 stack overflow, E0409 overflow), the message, the file, line and column of the expression that failed, the source line, and a help line. `iris run` and `--emit eval` render the native report with the source excerpt; a failure inside a standard-library function is reported at the line that called it, and an error in one of your own brought files in that file. What the program printed first is kept, in the interpreter too. `tests/runtime_errors.rs` holds both backends to the same code, message and position for each case in `tests/runtime_errors/`.
- **Integer arithmetic is checked** (SPEC 19.3): overflow stops with E0409 instead of wrapping silently natively, and constant folding no longer folds an overflow into a wrapped value. `wrapping_add`, `wrapping_sub` and `wrapping_mul` are the explicit wrap-around operations. About 2% on a native benchmark.
- **Clearer compile errors.** Every construct the lowerer used to reject as "unsupported expression -- ... This construct is not yet supported" now has a specific code and message: no such variant (E0122), `break`/`continue` outside a loop (E0123), an operation the value's type does not have (E0124), a wrong element count (E0125), a format string mismatch (E0126), a malformed `when` (E0127), an invalid assignment target (E0128), a value used as a trait it does not implement (E0129); E0103 now means only a genuine limitation. A type error mid-statement has a position. A keyword used as a name is one error with a fix, not a cascade. An error in a brought file is shown in that file.

- **`iris evolve-live`** ([`src/evolution/live.rs`](../src/evolution/live.rs)): a control loop whose controller evolves while it runs. The plant (`plant(PlantInput) -> PlantState`, record ABI) and the controllers (`policy(error, velocity) -> f64`) are IRIS; candidates and, with `--search`, a float search's winner are promoted through the seven gates between steps, and a promoted generation that breaks the actuator rating is rolled back in the same step. Worked example and observed run: [projects/evolving_cart_controller](../projects/evolving_cart_controller/README.md); covered by `tests/evolve_live_cli.rs`.
- **`iris evolve-serve`** ([`src/evolution/serve.rs`](../src/evolution/serve.rs)): serves a program's gateways over HTTP and promotes new versions of it while it runs. `POST /upgrade` takes a candidate's source through the seven gates against the operator's scenarios with traffic still flowing, and the promoted version takes over the live program state; `POST /rollback` restores the replaced version with the live state carried back. `ProgramCoordinator` gains `call` (serialised with every handoff, so no update is lost to a switch), `snapshot_state` and `rollback_carrying_state`, and `HotSwapEngine` gains `rollback_program_to_generation_with`. Worked example: [projects/self_upgrading_service](../projects/self_upgrading_service/README.md), an inventory service whose IRIS client runs on both backends; `tests/evolve_serve.rs` also checks a promotion under eight concurrent clients. Limits in [known issue #76](known-issues.md).
- **Differential tester** ([`tests/differential.rs`](../tests/differential.rs)): generates programs that combine features (records, enums with payloads, tuples, lists, maps, arrays, closures, floats, strings, loops with `break`, early `return`, program state) from a seed, runs each natively and in the interpreter, and requires identical output. A failing program is kept in `target/difftest/`; [`tools/difftest_reduce.py`](../tools/difftest_reduce.py) shrinks it to the lines that matter. It found twelve defects, all fixed (details in [known issues #82–#93](known-issues.md)):
  - LICM hoisted guarded divisions and indexing out of their guard (#82).
  - A parameter named like an LLVM temporary broke native builds (#83).
  - Floats printed differently on the two backends (#84); map iteration order differed between backends and runs (#85).
  - A closure over a fixed array corrupted the native heap (#86); a closure missed names used only inside an index (#87); a closure calling another closure failed type inference (#88).
  - A function could fall off its end without a value; this is now a compile error (#89).
  - A tag-only variant of a payload-carrying enum broke native builds (#90).
  - `val o: option<i64> = none()` did not take the annotation as its type (#91).
  - Strength reduction folded a float `x - x` to an integer zero (#92).
  - The interpreter stored string map keys with their quotes (#93).

  Regression tests: `tests/test_closure_capture_arrays.iris`, `tests/missing_return_value.rs`, `tests/test_differential_regressions.iris`.
- **AddressSanitizer builds:** `IRIS_SANITIZE=address` (any `-fsanitize=` value) builds native programs with the sanitizer on Linux and macOS: the runtime is compiled from source with it, generated functions are marked `sanitize_address`, and the link uses it. Leak reports are off by default (the runtime keeps some allocations for the process's life); `ASAN_OPTIONS=detect_leaks=1` turns them on. A new CI job, `sanitize`, runs the differential tester (seeds 1–60) and the corpus's both-backends check this way; [`tools/sanitize_linux.sh`](../tools/sanitize_linux.sh) runs the same job in a Docker container.
- **Standard-library reference tests:** the call coverage check in `tests/stdlib_coverage.rs` now requires a caller in an asserting source for every tracked public function. The remaining 477 entries have test calls. Runtime coverage depends on the installed backends. New reference tests check `std.crypto` against published vectors (MD5 from RFC 1321, SHA-1 from FIPS 180-4, AES-128 from FIPS-197 and SP 800-38A, RC4 from RFC 6229, the ChaCha20 quarter round from RFC 8439, base64 from RFC 4648, the WebSocket accept key from RFC 6455), `std.bitset` and `std.unicode` against hand-derived values, and `std.pcap` against a capture assembled byte by byte from the libpcap format and the IPv4, TCP and UDP RFCs.
- **Faster inner loop.** A small program builds natively in about 185 ms, down from about 640 ms: when the LLVM-C library is present the program is compiled in process (15 ms where starting clang cost 200), with the same `default<O3>` pipeline and AVX2/FMA features clang was given -- a 60M-iteration benchmark runs at the same speed either way -- and the prebuilt runtime objects are cached once per compiler version instead of being written, with 1 MB of C sources they did not need, into every build directory. Clang still compiles `-g` and sanitizer builds, and anything with `IRIS_USE_CLANG=1`. The interpreter is about twice as fast (a loop-and-call benchmark: 12.4 s to 6.1 s on a debug build, 1.05 s on release). `iris check` answers in about 75 ms for a 400-line program on a release build. `IRIS_VERBOSE=1` reports each build step and its time.
- **Diagnostics that teach.** Errors name the mistake in source terms, point at the exact token, and carry a fix where the intent is clear: `pritnln` -> `println`, `range(10)` -> `0..10`, `True` -> `true`, `fn` -> `def`, `if x = 2` -> `==`, `i++`, `elif`, `and`/`or`, single-quoted strings, `"n = " + 3` -> `to_str(3)`, `1 / 2.0` -> `1.0`, a misspelt or missing record field, `s.size()` -> `len(s)`, an unknown type (`integer` -> `i64`, `String` -> `str`), `bring std.mathz` -> `std.math`, a function from a standard module that is not brought. Fixes render as the corrected line, appear in `--error-format json` as `suggested_replacement`, and are quick fixes in the editor. Every error is reported -- all parse errors and one per function -- not only the first. `tests/diagnostic_quality.rs` keeps 39 common mistakes located (100%), explained (`iris explain` has an entry for every code the compiler emits, enforced by a source scan) and fixable where possible (58%), with no compiler internals shown.
- **Checks that were missing.** Calling a function with the wrong number of arguments (E0109) or an argument of the wrong type (E0110), assigning to a `val` (E0112), an unknown type name (E0111), an unknown standard module (E0115), a function that can end without returning (E0116), a `return` without a value (E0209), and an `if` without `else` used as a value (E0119) were all accepted, or failed later as an internal error. Type errors found after lowering now point at the expression (E0208 for mismatched branches, E0209 for return values) instead of naming IR values, and a non-exhaustive `when` names the variants it misses (E0210). Defects in IRIS itself are reported as "internal compiler error" (E0900) with `iris bug-report`, never as IR detail.
- **Newlines end statements; the return type is optional.** `push(xs, 1)` followed by `push(xs, 2)` on the next line is two statements -- the most common reason a correct-looking program failed to parse. A `(` at the start of a line no longer calls the value on the line before. `def f(x: i64) { ... }` returns `unit`.
- **New commands:** `iris check` (every error, no build), `iris watch` (run, test or check again on every save), `iris doctor` (the toolchain, end to end, with fixes), `iris new` (templates: app, cli, server, ros2, controller, each with passing tests), `iris bug-report`. `iris --help` is generated from the command definitions (it lacked `evolve-live` and `evolve-serve`), and `iris <command> --help` shows that command's options.
- **No silent fallback.** `--emit eval` used to rerun a program in the interpreter whenever the native build or run failed, so a native-only crash looked like a pass. It now reports the failure, and falls back only when no native toolchain exists (and says so). Removing the fallback exposed four native defects, fixed: `list_insert` stored a raw value where the runtime expects a boxed one (an access violation on every call); `gc_stats()` returned a boxed map (`map_len` read 0); an `extern def` of a C library function (`fabs`) was replaced by an aborting stub; and a list copied from an integer list (`list_slice`, `list_concat`) shared pointers into the original's storage, so freeing either corrupted the heap. Recursive choice types (`choice Nat { Zero, Succ(Nat) }`) failed natively too: their payloads were typed as records. A failed `assert` or panic now exits with code 101 instead of a crash code, and keeps the program's output; `iris run` builds into a temporary directory and prints only the program's output (`IRIS_VERBOSE=1` shows the build steps).
- **Flagship: a ROS 2 robot whose controller evolves while it drives** ([projects/evolving_turtle](../projects/evolving_turtle/README.md)). turtlesim's turtle is the plant of `iris evolve-live`: `ros2_plant.iris` publishes each command on `/turtle1/cmd_vel` and returns the next `/turtle1/pose`, keeping its ROS 2 connections in program state. In one command (`run.ps1` / `run.sh`) an allocating candidate is refused by the allocation-free proof, the unclamped LQR law is promoted and rolled back in the same step when it commands 9.4 units/s against a 2 units/s limit, the saturated law is promoted and settles the later moves in about two seconds, and the audit chain is verified. Verified on Windows (ROS 2 Humble, Cyclone DDS) and Linux (ROS 2 Humble, Fast DDS, headless turtlesim); `tests/evolving_turtle.rs` runs it wherever turtlesim and the bridge are available.
- **Awaitable sockets:** `await tcp_accept_async(listener, read_ms, write_ms)` and `await tcp_read_async(stream, max_bytes)` (`std.net`) wait for a connection or data without blocking the thread, so one thread serves many connections alongside its timers and channels. They are built on a new builtin, `async_readable(handle)`, a task that completes when the socket can be read; both executors (native and interpreter) wait on it with `poll` (`WSAPoll` on Windows). `tests/test_async_sockets.iris` serves two clients on one thread and answers the later one first, on both backends; a blocking server answers them in the other order. [projects/async_gateway](../projects/async_gateway/README.md) now runs entirely on one thread: its worker thread for accepting and reading is gone, and `tests/async_gateway.rs` still passes on both backends (64 concurrent requests, all in flight at once natively). Writes, connects and the HTTP client still block ([known issue #72](known-issues.md)).
- **Interpreter speed, measured:** the release-build interpreter runs about ten times faster than the debug build, and native code 10–25 times faster again; figures for four programs are in [known issues, capability boundaries](known-issues.md#rc1-capability-boundaries-2026-09-01). The interpreter now keeps a frame's values in a vector indexed by value id instead of a hash map: 24% faster on a tight loop, 6–15% on the others.
- **A failing `assert` says which one failed:** `assertion failed: a == 2 at tests/check.iris:4:5`, on both backends, including inside a function that was inlined. It used to say only `assertion failed`: natively with no position, interpreted at the call site of an inlined function. The parser adds the condition and position when it compiles a file; `assert(cond, message)` also takes a message of your own, evaluated only when the assert fails. Covered by `tests/assert_location.rs`.
- **Fixed:** on Linux, LLVM ORC (the JIT behind `evolve-live`, `evolve-serve` and the ORC halves of the ROS 2 tests) looked only for LLVM 23's library names, so with a distribution LLVM (Ubuntu's `libLLVM-18.so.1`) it was unavailable and those tests quietly ran natively only. It now tries the versioned names of LLVM 15 to 23, newest first, and `tests/ros2_live.rs` says when it skips ORC. Native builds on Linux no longer print "ld.lld link failed ... falling back to clang" (direct ld.lld linking is MinGW-only; clang is simply the linker there).
- **Fixed:** a native server on Windows could listen on a port another server was already listening on (`SO_REUSEADDR`), and the two split its connections; a busy port now fails to listen, as on Unix and in the interpreter ([known issue #95](known-issues.md)).
- **Contextual keywords:** `record`, `model`, `mod`, `effect`, `loop`, `spawn`, `par`, `defer`, `yield`, `select`, `to` and `by` introduce their constructs and are ordinary names everywhere else: `var record = 3`, `val to = 7`, `x.model`, `def select(xs, by: i64)`, a field called `loop`. Each was a reserved word, and a variable called `record`, `model`, `to` or `select` was a compile error that ordinary programs ran into. The rules are in [SPEC §2.3](SPEC.md#23-keywords); `tests/test_contextual_keywords.iris` uses each word as a name next to its construct, on both backends.
- **Fixed:** `unwrap` on an `err` or `none` now panics on both backends with the same message, including the error (`unwrap called on err: bad thing`). Natively it called `abort()` without flushing, so a program's earlier output was lost when stdout was a pipe; the interpreter reported "not yet supported — result_unwrap called on err".
- **Fixed:** `std.unicode` treated every byte from 0x80 as a UTF-8 continuation byte, so lead bytes were not counted and `codepoint_count("héllo")` was 4. `category` called Latin-1 letters `Lo` (À is `Lu`, é is `Ll`) and newline and tab `Zs` (they are `Cc`).
- **Fixed:** a user function named like a C library symbol (`send`, `free`, `log`) broke native linking on Windows and could replace the library's symbol for the runtime elsewhere. Native executables now name user functions `iris.<name>` ([known issue #75](known-issues.md); `tests/native_symbol_namespace.rs`).
- **Fixed:** `ProgramCoordinator::rollback` left the rolled-back generation's IR as the canary's baseline and handoff plan, so the next promotion was judged against code that was no longer running.
- **Program state on microcontrollers:** `iris embedded` accepts top-level `var`s of scalar type (`i64`, `f64`, `bool`) as globals in `.bss`, so a step function called repeatedly by the board support package can remember things between calls. The entry initialises them on its first call (bare-metal startup runs no constructors), and the proof covers that initialiser; other state types are rejected, and `prove_allocation_free` (the evolution gate) still refuses state. Worked example: [projects/uno_controls](../projects/uno_controls/README.md), with a toggle, a debounced four-mode lamp and a fixed-point PID, simulated on both backends and proven for the Uno (not yet flashed). See [docs/embedded.md](embedded.md).
- **LLVM backend fallback:** when the preferred LLVM-C library lacks a target's backend (the stock LLVM 23.1.1 Windows package has no AVR), object emission uses the first other installed LLVM-C that has it. `iris embedded --target arduino-uno` now works with LLVM 17 installed beside 23.1.1 and no `IRIS_LLVM_C_API`.
- **Fixed:** embedded objects referenced the hosted runtime's `iris_unhandled_effect_abort` through the weak fallbacks emitted for `extern` functions, so a firmware link would fail with an undefined symbol (since 2026-09-12). Bare-metal targets now get plain declarations ([known issue #77](known-issues.md)).
- [projects/async_gateway](../projects/async_gateway/README.md): an HTTP service whose requests are `async def` tasks on one thread, with per-request fan-out, deadlines (`timeout_after`), cancellation (`task_cancel`, `cancel_all`) and a first-answer race (`async_any`). `tests/async_gateway.rs` sends 64 concurrent requests to it on both backends; natively all 64 were in flight at once and answered in about 180 ms.
- `std.net`: `tcp_listen_local` and `tcp_listen_local_checked` listen on 127.0.0.1 only (runtime `iris_tcp_listen_loopback`, both backends). The `std.net` reference listed four functions that do not exist (`tcp_set_timeouts`, `tcp_write_exact`, `tcp_shutdown`, `tcp_close_stream`); it now lists the real ones, and its example runs.
- [projects/cli_tools](../projects/cli_tools/README.md): `csvq` (RFC 4180 CSV and JSON Lines: filter, select, exact grouped sums, CSV or JSON out), `logstat` (access-log analysis), `pcapinspect` (protocols, flows, top talker, SYN scans) and `tlsfp` (JA3/JA4 of every ClientHello, with an optional list of known fingerprints). `tests/cli_tools.rs` runs each on both backends and compares with an independent Python implementation (`samples/make_samples.py`), including ClientHellos captured from OpenSSL.
- **Program arguments:** `iris run tool.iris -- a b` and `iris tool.iris --emit eval -- a b` pass arguments to the program, and `args()` returns the program followed by its arguments on both backends. The interpreter used to return `iris.exe`'s own command line, and `iris run` passed nothing.
- `file_read_bytes(path) -> list<i64>`: a file's bytes, NULs included (`file_read_all` stops at the first NUL natively); empty if unreadable. `std.crypto` gains `md5_bytes`, `md5_str` and `md5_hex` (checked against the RFC 1321 vectors), for identifiers defined with MD5 such as JA3.
- `std.pcap` reads captures in either byte order and with nanosecond timestamps, adds `pcap_read_packet` and `dissect_udp`, and stops at a datagram's IPv4 total length.
- **Fixed:** `std.pcap` accepted only big-endian captures, so it rejected every capture tcpdump or Wireshark writes on x86; and short Ethernet frames' padding was read as TCP payload.
- **Fixed:** `std.tls` computed a "JA3" from three fields hashed with SHA-256, so no hash it printed could match a published JA3. It now follows Salesforce's definition (version, ciphers, extensions, groups, point formats; MD5). JA4 now takes the version from `supported_versions` (TLS 1.3 clients read as `12` before), includes the signature algorithms in part c, applies FoxIO's rule for non-alphanumeric ALPN values, and sets `d`/`i` from the SNI extension's presence. `TlsClientHello` gains `supported_groups`, `ec_point_formats`, `signature_algorithms`, `supported_versions` and `alpn_bytes`. `matched_threat` remains a coarse heuristic over the cipher and extension lists, not a lookup in a fingerprint database.
- **Fixed:** arrays of heap values (`["a", "b"]`, arrays of records) were empty in native code, so every load failed its bounds check ([known issue #79](known-issues.md)).
- **Fixed:** strings from `split` and `str_chars` were freed with their list even when a record field still held them, and the memory was reused: a log parser's `path` field read `"0"` natively ([known issue #80](known-issues.md)).
- **Fixed:** the native run behind `--emit eval` did not read the program's output until it exited, so a program printing more than a pipe holds blocked, timed out after 15 s, and silently fell back to the interpreter.
- [projects/llm_agent](../projects/llm_agent/README.md): a tool-calling agent whose tools are IRIS functions with typed arguments and results; arguments are decoded and checked into records before anything runs, and failures go back to the model as typed errors. `tests/llm_agent.rs` runs it on both backends against a mock OpenAI-compatible server and checks every request; it was also run against Mistral 7B in a local Ollama.
- `std.llm` tool calling: `LlmMessage` carries `tool_calls_json` and `tool_call_id`; `llm_tool_result`, `llm_assistant_turn` and `llm_tool_calls` (typed `LlmToolCall` with id, name and arguments) complete the loop the chat-completions protocol needs. **Fixed:** a response that only called tools reported its content as `"null"`.
- [projects/gridworld_inference](../projects/gridworld_inference/README.md): an active-inference agent that learns an unknown grid online (Dirichlet transition model with forgetting; actions by expected free energy with risk and a novelty term), reaches the best possible policy, and relearns when a wall appears mid-run. Compared with a random walk and the optimum; identical decisions on both backends.
- **Fixed:** `std.ais`'s `active_inference_step` returned action 0 for every model: its expected-free-energy loop never used the transitions or any preferences. It now computes the one-step expected free energy from the model (risk plus ambiguity), with uniform preferences; `model_expected_free_energy` and `active_inference_choose` take preferences ([known issue #81](known-issues.md); `tests/test_ais_active_inference.iris`).
- **Fixed:** global `const`s were lowered in hash order, so the IR, and with it the embedded proof fingerprint, changed between builds of the same source. They are now lowered in name order ([known issue #78](known-issues.md)).
- Projects built on the rclcpp-backed `std.ros2`: [turtlesim_autopilot](../projects/turtlesim_autopilot/README.md) (services, an action, topics, live-tunable parameters and tf2 against a running turtlesim) and [lifecycle_sensor_fusion](../projects/lifecycle_sensor_fusion/README.md) (an rclcpp_lifecycle node driven by itself or by `ros2 lifecycle`). Each has an offline `simulate.iris` checked on both backends.
- **ROS 2 on the real client stack:** `std.ros2` now runs on rclcpp, rclcpp_action, rclcpp_lifecycle and tf2_ros through a C++ bridge ([`src/runtime/ros2`](../src/runtime/ros2), built with `python build_ros2_bridge.py`). Any installed message type can be published, subscribed and built from JSON, with exact `f64`s and field paths (`"ranges[3]"`, `"header.stamp"`); services, clients, action servers and action clients run on rclcpp's own base classes; parameters are the node's rclcpp parameters (ranges and read-only descriptors enforced); lifecycle nodes are rclcpp_lifecycle nodes; tf2 buffers are fed by a TransformListener and written by tf2_ros broadcasters; timers follow the node's clock. rclcpp callbacks become events that `spin_once(ctx, timeout_ms)` returns. Verified against ROS 2 Humble on Windows with Cyclone DDS: `tests/ros2_live.rs` (native and ORC) and [`tools/ros2/interop_check.py`](../tools/ros2/interop_check.py), whose 16 checks include `ros2 topic echo/service call/param set/lifecycle set/action send_goal`, `tf2_echo`, and the C++ `talker`, `add_two_ints_server`, `fibonacci_action_server` and `static_transform_publisher`. Also built and verified on Linux (ROS 2 Humble, Ubuntu 22.04, Fast DDS) on 2026-10-20 with [`tools/ros2/linux_check.sh`](../tools/ros2/linux_check.sh): the live tests native and through ORC, and all 16 interop checks. Details and limits in [docs/ros2-build.md](ros2-build.md).
- **Program state:** `var name: Type = value` at the top level declares a variable that lives as long as the running program: initialised before `main` (natively by a constructor, in the interpreter on first use), readable and writable from every function, including record field updates (`stats.count = stats.count + 1`). Native programs keep it in LLVM globals with the GC's reference counts; the interpreter keeps it per module and process, so spawned threads share it as native code does. Covered by `tests/test_program_state.iris` on both backends.
- **Governed whole-program evolution:** `iris evolve --manifest program.json --scenarios scenarios.json` promotes a program with several gateways through the seven gates ([`src/evolution/program.rs`](../src/evolution/program.rs)). Scenarios start from the program's state (optionally overridden by name) and call gateways in order; results are compared as JSON with the replaced generation's, and the constitution judges every step. At activation the live generation's state is read natively and written into the candidate before the atomic switch, by name and type; new variables start fresh, removed ones are dropped, and a type change is refused. Rollback returns to the replaced generation with its own state. Covered by `tests/evolution_program.rs` and `tests/evolution_cli.rs`.
- **Record policies:** `iris evolve --abi record` promotes `def policy(s: In) -> Out` where both are records of `f64`, `i64` and `bool` fields; canary cases and constitution checks are field by field (`--bound force=-5:5`), and the promoted policy is served natively with `HotSwapLease::call_record`. Covered by `tests/evolution_record_abi.rs`.
- **Float search that promotes:** `iris evolve-search --abi f64:N` evolves control laws over N `f64` inputs ([`src/evolution/float_search.rs`](../src/evolution/float_search.rs)) — seeded with the least-squares affine law, scored under linear scaling, with constant polishing — and `--promote` sends the winner through the same seven gates as a hand-written candidate (it can carry the allocation-free proof). `iris evolve` and `evolve-search --promote` now share one promotion path.
- **True async:** `async def` bodies compile into resumable state machines ([`src/pass/async_lower.rs`](../src/pass/async_lower.rs)) run by a cooperative executor on the calling thread, identically under the interpreter ([`src/interp/async_exec.rs`](../src/interp/async_exec.rs)) and natively (`iris_runtime.c`). An `await` inside an `async def` suspends only that task: values live across it are kept in the task's frame, and the thread runs other tasks meanwhile. 20,000 concurrent tasks run in under a second natively. New builtins: `async_sleep(ms)` (timers complete in deadline order), `async_yield()`, `async_recv(ch)` (also what `await ch` does inside an `async def`: receive without blocking the thread), `async_any(t1, t2, ...)` or `async_any(list)` (select: the index of the first task to finish; losing timers and receives are cancelled, so a losing receive never takes a value), `task_done(t)`, `task_cancel(t)` and `task_cancelled(t)`. `std.async` adds `timeout_after[T]`, `join_all[T]` and `cancel_all[T]`. Idle executors sleep until the next timer or until any thread sends on a channel, and a blocking `recv` keeps the waiting thread's tasks running. Natively, a task is freed once the program and executor are done with it (the compiler releases a handle used exactly once, by an `await` or `async_any`): 200,000 loop iterations with three awaits each run in constant memory. `task<T>` is a type you can write (`list<task<i64>>`), and generic `async def`s infer `T` from a `task<T>` argument. Covered by `tests/test_async_tasks.iris` (same output on both backends) and `tests/async_await.rs`; limits in [known issue #72](known-issues.md).
- `control_f64` evolution ABI ([`src/evolution/mod.rs`](../src/evolution/mod.rs)): policies of the form `(f64 × N) -> f64`, N = 1..8, promoted through the same seven gates as `(i64) -> i64` via `evaluate_and_promote_control` / `observe_or_rollback_control`. Non-finite outputs always fail the constitution. Records and collections are excluded on purpose: they are heap-backed in IR and could never carry the allocation-free proof.
- `EvolutionPolicy.require_allocation_free`: the `resource_and_abi` gate now optionally requires `prove_allocation_free` ([`src/codegen/embedded.rs`](../src/codegen/embedded.rs)), the embedded backend's IR-level proof (no heap, host services or non-tail recursion), generalised to any scalar entry. New policy fields are omitted at their defaults, so existing policy hashes in audit logs are unchanged.
- `examples/evolving_controller.rs`: a cart controller evolved live under the proof — an allocating and a NaN-producing candidate are rejected, an unsaturated PD is promoted and then rolled back on a field violation, a saturated PD becomes active. Covered by `tests/evolution_control_abi.rs`.
- Native source-level debugging: `iris build -g` emits DWARF line tables, function scopes and scalar parameters mapped to `.iris` files (including brought modules, via a per-build source map) at `-O0`, debuggable with gdb/lldb. `iris dap` launch configurations accept `"native": true` to relay the session to GDB's DAP mode ([`src/dap_native.rs`](../src/dap_native.rs)); the VS Code extension has a "Debug Native Binary" snippet. The lowerer now records a line position for every instruction (`SpanTable::line_spans`), re-attached after the debug passes move code. Covered by `tests/native_debug_info.rs` and `tests/dap_native.rs`; all 40 buildable examples build with `-g` and produce the same output.
- `iris evolve` gains `--abi i64|f64:N`, `--require-allocation-free` and `--validate interpreter|sandbox`. Sandbox validation compiles one native harness (tests, rollback probe, canary, with bit-exact `f64` transport) and runs it in the zero-capability worker sandbox, failing closed where none is enforced.
- **No more silent `i64`:** a used value whose type nothing in the program determines is now error E0207 ("type annotations needed"), pointing at the statement that produced it ([architecture note §4.1](history/architecture-vs-rustc.md)). Unread unknown parts of compounds (`ok(5)`'s error type, an unused `list()`) stay legal. The whole corpus, every stdlib module and all projects compile unchanged; `list_pop` gained the inference constraint it was missing. `IRIS_INFER_DEFAULTS=allow|report` restores or audits the old behaviour.
- **`dyn Trait` everywhere it is expected:** a concrete record now becomes a trait object as a function's tail value, at an early `return`, in each `if` branch of a returned value, and in a record field (whose method list used to be empty because records are registered before traits). A record that does not implement the trait is a compile error (E0108).
- **Native debugger locals:** `iris build -g` describes `val`/`var` bindings, loop-carried `var`s and `str` values (shown as text), and keeps parameters visible after their last use. The preprocessor now replaces directive and inactive lines with blanks of the same byte length, so line numbers and byte offsets after `#define`/`#if` match the source (fixing both debug line tables and diagnostics).
- **Linux and macOS worker sandboxes:** Linux uses Landlock (filesystem, and TCP on ABI 4+) plus seccomp-bpf (no sockets, no new processes, no signals to other processes, no namespaces, mounts, io_uring or BPF) and rlimits, applied between `fork` and `exec`; verified in a Linux container. macOS uses a deny-default Seatbelt profile via `sandbox-exec` with rlimits and a resident-memory-sampling supervisor; it is exercised only by the macOS CI job. Both fail closed when their mechanism is unavailable. CI now installs gdb on Linux and requires the debugger and sandbox tests to run rather than skip.
- Language server: hover documentation for every keyword, scalar type and contextual word ([`src/lsp_docs.rs`](../src/lsp_docs.rs)) with explanation, idiom and an example that `cargo test` compiles and runs; completions carry the docs; 17 missing keywords added to completion; math builtin hovers show their generic signatures.
- CLI: `--sandbox`, `--no-cache`, `--strict-effects` and `--error-format` are global, so they may follow the subcommand (`iris run --sandbox file.iris`). `-o` and `--target` remain top-level only because `embedded`/`docs` define their own.
- VS Code extension 1.0.7 (see `vscode-iris/CHANGELOG.md`).
- Hot-swap leases resolve the entry address once at install: a policy call drops from ~5 µs to ~0.1 µs (debug build).
- **Fixed:** Windows native binaries imported `libwinpthread-1.dll` and so failed to start without MSYS2 on PATH (and always inside an AppContainer, `STATUS_DLL_NOT_FOUND`). winpthread is now linked statically when `libwinpthread.a` is present.
- **Fixed:** under `--strict-effects`, `effect pure` was treated as an effect tag named `pure` — it leaked into callers' rows (`main has effects alloc, pure`) and produced a spurious "declares effect `pure` that the body doesn't use" warning.
- Native hexadecimal (`0x...`) and binary (`0b...`) integer literals with optional digit separators (`_`) in [`src/parser/lexer.rs`](../src/parser/lexer.rs).
- Comprehensive binary byte buffer library (`std.buffer`, [`src/stdlib/buffer.iris`](../src/stdlib/buffer.iris)): Safe, length-tracked octet buffers handling arbitrary binary protocols with embedded null bytes (`0x00`) without truncation, hex parsing (`from_hex`), string ingest (`from_str`), lossy ASCII conversion (`to_ascii_lossy`), buffer slicing (`slice`), concatenation (`concat`), binary subsequence search (`find`, `contains`), and both big-endian and little-endian integers (`u16_be`, `u32_be`, `u16_le`, `u32_le`).
- Pure IRIS Cryptography & Block Ciphers (`std.crypto`, [`src/stdlib/crypto.iris`](../src/stdlib/crypto.iris)): Implemented native symmetric RC4 stream cipher (`rc4_crypt_bytes`, `rc4_crypt_buffer`, `rc4_crypt_str`), RFC 7539 ChaCha20 32-bit Quarter-Round transformation (`chacha20_quarter_round`, `rotl32`), side-channel resistant constant-time byte and string comparisons (`timing_safe_equal`, `bytes_timing_safe_equal`), pure IRIS SHA-1 (RFC 3174) cryptographic hash function (`sha1_bytes`, `sha1_buffer`, `sha1_str`), binary-safe Base64 encoder (`bytes_to_base64`), RFC 6455 WebSocket handshake accept key derivation (`websocket_accept_key`), and full NIST FIPS 197 AES-128 symmetric block cipher implementation with 10-round key expansion (`aes128_key_expansion`), Galois Field $GF(2^8)$ multiplication (`aes_xtime`, `aes_gf_mul`), forward/inverse S-box substitutions, ECB block encryption/decryption (`aes128_encrypt_block`, `aes128_decrypt_block`), and Cipher Block Chaining (CBC) with PKCS#7 padding and constant-time unpadding validation (`aes128_encrypt_cbc`, `aes128_decrypt_cbc`).
- Interactive WebSocket Protocol & Streaming Server (`std.net`, [`src/stdlib/net.iris`](../src/stdlib/net.iris)): Added `tcp_read_bytes` and `tcp_write_bytes` bridging sockets directly to `ByteBuffer`. Implemented RFC 6455 HTTP Upgrade handshake extraction and server response negotiation (`ws_extract_key`, `ws_server_handshake`), RFC 6455 frame encoding/decoding (`ws_encode_frame`, `ws_decode_frame`), 4-byte XOR payload unmasking (`ws_unmask_payload`), and high-level bidirectional streaming helpers (`ws_send_text`, `ws_send_binary`, `ws_send_ping`, `ws_send_pong`).
- Offline PCAP Threat Hunter Tool (`tools/pcap_hunt.iris`, [`src/stdlib/pcap.iris`](../src/stdlib/pcap.iris)): Standalone offline network forensics utility dissecting Libpcap 2.4 capture files, reconstructing Ethernet II frames (`dissect_ethernet`), IPv4 packets (`dissect_ipv4`), and TCP segments (`dissect_tcp`). Inspects multi-layer network streams for MITRE ATT&CK adversarial techniques, identifying SYN Port Sweeps (T1046), Log4Shell JNDI RCE (T1190), Apache Struts2 OGNL RCE (T1190), Spring4Shell ClassLoader RCE (T1190), GNU Bash Shellshock (T1059), and Apache Path Traversal (T1083), generating structured forensic audit scorecards.
- Extended TLS 1.3 / 1.2 JA4+ Fingerprinting (`std.tls`, [`src/stdlib/tls.iris`](../src/stdlib/tls.iris)): TLS 1.2/1.3 Record and ClientHello handshake dissection (`tls_parse_record`, `tls_parse_client_hello`), Server Name Indication (SNI) extraction, ALPN protocol negotiation parsing (`0x0010`), GREASE filtering, JA3 attacker tool fingerprinting (`tls_calculate_ja3`), and advanced JA4+ transport fingerprinting (`tls_calculate_ja4`) generating 10-character protocol descriptors (`ja4_a`), sorted hex cipher hashes (`ja4_b`), and sorted extension hashes (`ja4_c`) with threat database matching against Cobalt Strike, Metasploit, Python requests, and legitimate HTTP/2 browsers.
- Live Network Server & Inline IDS Exploit Defense in Aegis-IRIS ([`projects/intrusion_detection_system/`](../projects/intrusion_detection_system/)): Integrated real OS loopback socket serving (`127.0.0.1:18088`), non-blocking Slowloris socket starvation timeout eviction, and Stage 0.5 `std.tls` JA3/JA4 exploit tool detection.
- Comprehensive Standard Library Maturation (`std.math`, `std.time`, `std.collections`, `std.queue`, `std.string`, `std.json`, `std.bitset`, `std.path`, `std.deque`, `std.heap`, `std.set`):
  - `std.math` ([`src/stdlib/math.iris`](../src/stdlib/math.iris)): Added fundamental mathematical constants (`PI`, `TAU`, `E`, `SQRT2`, `LN2`, `LN10`), floating-point utilities (`deg_to_rad`, `rad_to_deg`, `atan2`, `hypot`, `sinh`, `cosh`, `tanh`, `lerp`, `inv_lerp`, `remap`, `smoothstep`, `is_close`, `round_to_decimals`), number theory and combinatorics (`is_prime`, `next_prime`, `factorial`, `permutations`, `combinations`, `is_power_of_two`, `next_power_of_two`, `integer_sqrt`, `pow_i64`), and list statistics (`sum_f64`, `mean`, `variance`, `std_dev`, `min_in_list`, `max_in_list`).
  - `std.time` ([`src/stdlib/time.iris`](../src/stdlib/time.iris)): Added `Duration` & `DateTime` records, Gregorian civil calendar epoch conversions (`epoch_ms_to_datetime`, `datetime_to_epoch_s`), leap year/month rules, ISO 8601 formatting (`format_iso8601`), date formatting (`format_date`), and duration arithmetic.
  - `std.collections` ([`src/stdlib/collections.iris`](../src/stdlib/collections.iris)): Added list algorithms (`list_reverse`, `list_unique`, `list_count`, `list_all_equal`, `list_sum`, `list_min`, `list_max`, `list_take`, `list_drop`, `list_swap`, `list_flatten`) and map utilities (`map_values_list`, `map_clone`, `map_has_key`).
  - `std.queue` ([`src/stdlib/queue.iris`](../src/stdlib/queue.iris)): Added compaction (`queue_compact`), list conversions (`queue_to_list`, `queue_from_list`), and membership queries (`queue_contains`).
  - `std.string` ([`src/stdlib/string.iris`](../src/stdlib/string.iris)): Added `capitalize`, `truncate`, `truncate_with`, `reverse_str`, ASCII character classification predicates (`is_ascii_digit`, `is_ascii_alphabetic`, etc.), dynamic programming `levenshtein_distance`, and `hamming_distance`.
  - `std.json` ([`src/stdlib/json.iris`](../src/stdlib/json.iris)): Added RFC 8259 character escaping (`json_escape`), JSON literal formatting (`json_bool`, `json_num_i64`, `json_num_f64`, `json_null`), and typed getters/setters (`json_set_bool`, `json_set_i64`, `json_set_f64`, `json_get_bool`).
  - `std.bitset` ([`src/stdlib/bitset.iris`](../src/stdlib/bitset.iris)): Added set algebra (`bitset_union`, `bitset_intersection`, `bitset_difference`, `bitset_xor`), `toggle_bit`, subset and intersection predicates (`bitset_is_subset`, `bitset_intersects`), clone, and bidirectional index list conversions (`bitset_from_indices`, `bitset_to_indices`, `bitset_max_bit`).
  - `std.path` ([`src/stdlib/path.iris`](../src/stdlib/path.iris)): Added POSIX path normalization for Windows backslashes (`path_to_posix`), multi-segment joining (`path_join_all`), extension validation (`path_has_extension`), parent directory query (`path_parent`), and wildcard glob matching (`path_matches_glob`).
  - `std.deque` ([`src/stdlib/deque.iris`](../src/stdlib/deque.iris)): Renamed `len` to `deque_size` and `is_empty` to `deque_is_empty` to avoid shadowing core builtins, added list conversions (`deque_to_list`, `deque_from_list`), `deque_contains`, `deque_clear`, and cyclic rotations (`deque_rotate_left`, `deque_rotate_right`).
  - `std.heap` ([`src/stdlib/heap.iris`](../src/stdlib/heap.iris)): Added empty-list safe construction in `heap_from_list`, `heap_contains`, and `heap_clear`.
  - `std.set` ([`src/stdlib/set.iris`](../src/stdlib/set.iris)): Added empty-list safe construction in `set_from_list`, `set_clone`, and `set_clear`.
  - Testbench ([`tests/test_mature_stdlibs.iris`](../tests/test_mature_stdlibs.iris)): Added full end-to-end unit test suite validating all 11 standard library domains.
- Continuous Background Learning & In-Flight Model Hot-Swapping ([`projects/continuous_background_learning/`](../projects/continuous_background_learning/)): Implemented end-to-end continuous learning architecture solving the multi-episode pause limitation from `docs/direction.md`. Features a 50 Hz real-time front-end control loop tracking reference trajectories without frame drops or halts, an asynchronous concurrent background parameter identification worker (`spawn`) ingesting streaming state transitions over channels, online Normalized LMS gradient descent with deadband noise immunity identifying physical plant drift (mass $\times 2.8$, friction $\times 3.6$, bias $+0.85$ Nm), zero-downtime model hot-swapping in-flight, a 2D ASCII real-time oscilloscope display, and mission debriefing scorecards.
- IRIS Mission Intelligence Research Prototype ([`projects/mission_intelligence/`](../projects/mission_intelligence/)): Autonomous scientific discovery and spacecraft decision pipeline targeted for 2029 mission readiness (Eclipse Softworks). Implements 4-stage architecture: Keplerian orbital simulation with realistic sensor noise and injected anomalies (plasma flares, thermal degradation, sensor dropouts), autonomous planetary dipole equation recovery ($B(r) = k \cdot r^p$ with $R^2 = 0.9997, p = -2.981$), 3.8-sigma residual anomaly detection, active epistemic experiment planning (+181% scientific yield advantage over fixed schedules), and an independent 4-gate hard safety governor guaranteeing zero flight hardware breaches.

### Changed

- `std.ros2`'s IRIS-side stand-ins are gone in favour of the real ROS 2 objects: `lifecycle_new` / `lifecycle_transition` / `lifecycle_can_publish` and the `LifecycleNode` record are replaced by `lifecycle_node_create` and `lifecycle_configure`/`activate`/`deactivate`/`cleanup`/`shutdown` on an rclcpp_lifecycle node, whose transition ids are lifecycle_msgs' (configure 1, cleanup 2, activate 3, deactivate 4); `TransformBuffer` is now a handle to a tf2 `BufferCore` (same functions; lookups now chain through intermediate frames). The typed `publish_*`/`take_*` helpers carry exact doubles instead of 1e8-scaled integers; the `iris_rcl_*` C functions keep their scaled contract. The old C bridge (`ros2_bridge.c`), its CRT shim and `build_ros2_dll.py`/`build_ros2.bat` are removed.
- `ffi_open` (interpreter and native runtime) no longer prepends one machine's ROS 2 install to `PATH` or forces `AMENT_PREFIX_PATH`; ROS 2 programs run in a sourced environment, or with the ROS 2 `bin` directory on `PATH`.
- Calling an `async def` returns a `task<T>`, not a `chan<T>`, and no longer runs the body on a worker thread. `await` and `recv(t)` still yield the result; a value annotated `chan<T>` (for example `list<chan<i64>>`) holding tasks is now a type error that says to write `task<T>`. `async_worker_count()` / `async_queued_tasks()` now describe only the `spawn` workers.

### Fixed

- Mutable slice writes now reach the caller in direct interpreted calls.
  Native directory existence checks and garbage collection completion
  results agree with the interpreter. SQLite numeric columns survive
  conversion to strings in interpreted queries.
- UDP binding accepts a port on both backends. Sending uses the supplied
  payload and reports failure. Receiving preserves the sender address,
  port and colons in the message.
- The optimizer preserves checked reads and arithmetic with discarded results.
  `iris explain` now covers E0277 and E0507.
- String slices clamp byte offsets and omit incomplete UTF-8 code points.
  Code that needs a single byte should use `str_index`. String repetition
  reports E0409 when the result size overflows.
- JSON escaping preserves multibyte text and escapes ASCII control bytes.
  Windows path conversion preserves Unicode and repeated separators.
  Character searches in paths return the byte offset of a whole code point.
- `std.string` reverses whole code points and keeps truncated strings within
  their byte budget. HTTP server helpers reject nonpositive request limits
  with `-1`. The TLS helper uses the supported result fallback operator.
- Strict effect checking now accepts `std.http` and the busy label in
  `std.ui_layout` without unused-effect warnings.
- Downloaded archives now require one matching SHA-256 entry. Explicit
  installer version flags select that release even beside a local bundle.

- Forwarding a statement-only function's `unit` result now works in both native
  and interpreted code. The optimizer previously left an undefined value (E0900).
- A call to a function that always panics now stops execution at the original
  source location, even when the caller discards the result.
- Native `list_get` copies fixed scalar arrays before the list can release
  their storage. A pending async receive now owns a channel reference until
  completion or cancellation.
- The interpreter checks for a working Python launcher before executing a
  script. On Windows it prefers `python`, matching the native runtime.
- Release tags must match the compiler version and pass language checks.
  Prereleases skip publication to stable package channels.

- `std.math`'s `atan2` was a polynomial approximation off by up to 0.004 rad; three Newton steps on `y cos t - x sin t = 0` now make it exact to double precision (checked against libm at 14 points on both backends).
- A brought module's parameters and locals named like one of its own functions were compiled as references to the function: the merge renamed every identifier matching a module item to `module__name`, regardless of scope, so `def tag(label: str)` beside `def label(...)` failed with E0101 ("expected 'str' but found 'fn(...) -> str'"). The rename now respects parameters, `val`/`var`, loop variables, lambda parameters, `when` bindings, `select` bindings and handler parameters ([`src/compiler.rs`](../src/compiler.rs)); a call `name(...)` still reaches the module's function unless the local holds a closure, matching the lowerer. It also reaches `for ... step` expressions and `spawn(group)` expressions it used to skip. Covered by `test_bring_file_locals_shadow_module_functions`.
- The interpreter's `ffi_open` overwrote `AMENT_PREFIX_PATH` in the C runtime's environment even when a sourced ROS 2 environment had set it, hiding overlay workspaces from anything loaded through FFI.
- Sandboxed native validation (`iris evolve --validate sandbox`) failed with `STATUS_DLL_NOT_FOUND` on machines with OpenBLAS in `C:\openblas`: every native build linked it, and the AppContainer cannot load it. Validation harnesses are now built self-contained.
- Native programs lost everything they had printed when they panicked or failed a bounds check with stdout redirected: `abort()` does not flush stdio. The runtime now flushes stdout first.
- On Windows, native `to_str` of an `i64` beyond 32 bits was truncated (`6000000000` printed as `1705032704`), as was printing a boxed `i64`; `read_i64` stored only 4 bytes, so `-5` read as `4294967291`. The runtime formatted `int64_t` as `long`, which is 32 bits there; it now uses `PRId64`/`SCNd64`.
- Native programs were quadratic in their allocation count: the registry that tells heap strings from string constants was a flat array searched linearly on every string free and every `realloc`, and the refcount table had a fixed 4,096 buckets. A loop building 200,000 strings took 25 s (24.8 s of it in exit cleanup); it now takes 0.4 s. The registry is a hash set, the refcount table grows, and exit cleanup drains it linearly.
- The MSVC build of the runtime treated `pthread_cond_timedwait` as an immediate return, so a timed channel receive never timed out (it spun until a value arrived); the shim now waits on the Win32 condition variable and reports `ETIMEDOUT`. It also gained `pthread_cond_broadcast`.
- In-place record field mutations in loops ([`src/lower/mod.rs`](../src/lower/mod.rs)): Unwrapped `AstExpr::FieldAccess` chains down to the root identifier in `collect_rebound_vars_in_stmt`, ensuring base records persist mutations across loop iterations. Added compound assignment (`+=`, `-=`, etc.) lowering support on record fields.
- Parser recursion depth limit ([`src/parser/parse.rs`](../src/parser/parse.rs)): Raised `MAX_PARSER_DEPTH` from 16 to 32, eliminating premature `E0007: recursion limit exceeded` errors on deeply nested expressions and multi-branch `if-else` cascades.
- Spawn lowering removes unused lifted parameters and capture arguments. This
  prevents unused surrounding records from entering task capture ownership and
  fixes the learning scheduler's native heap-corruption regression. Capture
  ordering remains deterministic, with tests for nested tasks and shadowing.

## [1.0.0-rc2] — 2026-09-16

### Added

- Autonomous Evolutionary Lab & MAP-Elites search engine: `iris evolve search` with multi-dimensional behavioral descriptors, quality-diversity archives, genetic mutation operators, and polyglot code generation (IRIS, C, Python).
- High-Performance Scientific Simulation Suite (`tools/crunch/`): N-Body Gravitational Dynamics (`three_body.iris`), Spiral Galaxy Particle Collision (`galaxy_sim.iris`), 2D Navier-Stokes Aerodynamic Wind Tunnel (`wind_tunnel.iris`), with full CLI telemetry and visualization runner.
- Native Neural Dialogue Model & Machine Learning Suite (`tools/neural_dialogue/`): Character-level neural dialogue model using `std.ml` and `std.dataset`, autoregressive sampling, streaming inference, and interactive conversational loop.
- Real-world Biomedical & Epidemiological modeling (`examples/human_problems/`): Monte Carlo epidemic diffusion, antimicrobial peptide biophysics, GPU/SIMD genomic sequence alignment.
- Python C-ABI bindings and cross-language genome bridge (`crates/iris_ffi`, `bindings/python`).
- LLVM 23.1.1 release toolchains, version-aware Windows dependency upgrades,
  versioned LLVM-C discovery, and the `IRIS_LLVM_C_API` override.
  catalog checks. Added real localhost LLM verification and Rust ORC embedding
  examples alongside separately classified SDK/board integrations.

- VS Code Test Explorer discovery plus run/debug profiles for zero-argument
  `test_*` functions, backed by a DAP named-function launch entry.
- Rich LSP hovers for functions, traits, and algebraic effects, including
  documentation, generic signatures, declared/inferred effects, and explicit
  unsafe-region status.
- Exact-range dead/unused, unreachable, unsafe, and possible-infinite-loop
  diagnostics with semantic-token modifiers and LSP unnecessary tags.
- A compiler-sourced standard-library completion registry covering the current
  AIS, ML/NN/tensor, ROS 2, LLM, reflection, metaprogramming, and networking
  modules.
- In-process LLVM ORC JIT loading and ABI-verified, lease-safe hot swapping.
- Generation-conditional rollback with deterministic SHA-256 ABI fingerprints.
- Transactional speculative state and staged filesystem rollback.
- `iris evolve`, a bounded seven-gate promotion workflow with pinned
  constitutions, shadow canaries, automatic rollback API, and a tamper-evident
  JSONL audit chain.
- Allocation-free embedded bundles and physical Arduino Uno validation.
- Differentiable tensor/NN control-flow coverage and AIS/ROS 2 v2 examples.
- V2 whole-program evolution manifests with reviewed JSON, command, and scalar
  gateways; explicit JSON state handoff; atomic multi-gateway leases; and an
  immutable content-addressed candidate artifact store.
- Bounded eight-generation hot-swap history with exact-generation rollback.
- Mandatory persisted `--audit-head` verification for `iris evolve`.
- Enforced Windows native-worker sandbox: ephemeral zero-capability LPAC,
  opt-out from broad application-package access, suspended startup before Job
  assignment, memory/CPU/process limits, bounded stdout/stderr, wall-time
  termination, token attestation, and fail-closed unsupported platforms.
- Explicitly acknowledged unrestricted whole-program activation with isolated
  authority, v2 manifest/ABI validation, ORC materialization, atomic leases,
  generation history, and exact rollback.
- Compiler-hosted typed metaprogramming via `iris meta` and `std.meta`, including
  typed/effect/ABI/CFG metadata, IR emission, and fully recompiled UTF-8 edits.
- Typed TCP stream/listener APIs with timeouts, exact writes, bounded reads,
  shutdown/close, and result-based transport errors.
- Status-bearing HTTP requests with custom headers, bodies, timeouts, bounded
  responses, Windows WinHTTP TLS/certificate validation, and JSON path queries.
- `std.llm` provider-neutral chat, tool-call, embedding and local-model APIs.
- Production `std.ml` model session/registry/health lifecycle and `std.ais`
  degraded/emergency agent lifecycle.
- Fixed-size native async executor (maximum 32 workers) shared by `spawn` and
  lowered `async def`, cooperative queue helping during nested `await`, and
  scheduler telemetry through `std.async`.
- Structured task-group cancellation queries in `std.async`:
  `cancellation_requested()` for the current task and
  `task_group_cancelled(group)` for explicit group state.

### Changed

- `iris fmt` is now comment- and literal-preserving, parse-safe, idempotence
  tested, line-width aware, and configurable by the VS Code extension.
- Supported Windows MinGW native builds emit objects through LLVM-C and link
  directly with `ld.lld`; Clang is no longer the normal fallback for that path.
- Public examples use the locked `def`/`val`/`record`/`choice`/`bring` syntax and
  the earlier 116-entrypoint collection passed an IR compilation audit. The
  replacement learning catalog now checks native execution and interpreted
  results separately; see `examples/catalog.json` for current coverage.
- Extern functions accept explicit effect contracts; the AIS/tensor/NN/ML graph
  passes strict effect checking with deterministic deduplicated diagnostics.
- The complete Rust workspace passes `cargo clippy --all-targets -- -D warnings`
  while retaining the declared Rust 1.75 MSRV.
- Collection/string `join` is inferred as allocation rather than task joining;
  concurrency primitives use the spellable `thread` effect instead of the
  reserved `spawn` keyword.
- Native task groups now share the bounded executor with `spawn`/`async def`.
  `task_group_join` closes the group, helps queued work while waiting, and
  avoids one OS thread per grouped task.

### Fixed

- Native `par_map` now carries the list element/result types through lowering
  and calls IRIS closures through generated ABI adapters. Results retain input
  order, and worker-creation failure falls back to safe inline execution.
- Channel `select` now preserves the selected channel's element type instead of
  leaking an unresolved inference type into native code.
- Nested native task-group captures use the correct runtime boxing helper, and
  Windows timed channel receive now converts the system clock epoch correctly.
- The source test runner now supports checked compile-fail directives and
  diagnostic substrings. Legacy result-returning fixtures were converted to
  zero-status assertion wrappers, and the stale syntax/known-broken backlog was
  reduced to the single import-only documentation fixture.
- LSP integration tests now distinguish error diagnostics from unused-code
  hints, preserving dead-code highlighting without classifying valid programs
  as compiler failures.
- `iris test` now preserves a program's own `main` under an internal symbol
  when running any other `test_*` function, preventing duplicate LLVM `main`
  definitions. Named native eval entries use the same collision-free wrapper,
  and native test processes now use the configured execution timeout instead
  of being able to freeze the full suite indefinitely.
- `iris bench <file> [-n N]` now reaches the benchmark runner instead of
  evaluating the file once, restoring numeric performance-gate output.
- Public compiler-to-module APIs now run lowering and optimization on the same
  guaranteed 64 MiB stack as CLI compilation, removing Linux/macOS test-thread
  stack overflows for larger integration programs.
- Parser recovery treats an empty token slice as EOF instead of indexing past
  the stream, closing the fuzz-discovered panic.
- UDP numeric-address validation no longer depends on the non-portable
  `INADDR_NONE` macro, allowing the C runtime to compile on current macOS SDKs.
- Scalar fixed-array checks now call a checked runtime boundary without
  splitting the surrounding IR block. This preserves valid LLVM phi
  predecessors for array access inside `while` and `for` loops.
- Windows CI installs the UCRT64 sysroot used by the required direct MinGW
  `ld.lld` regression test.
- Parser recovery now guarantees forward progress at every module nesting
  level, so an unexpected declaration separator or closing brace reports a
  diagnostic instead of hanging the compiler or language server.
- Native builds now discover a bundled `sqlite3.dll` beside the IRIS compiler
  before searching `PATH`, allowing database programs to compile and run from
  isolated build directories and release installations.
- Native scalar-array field aliases now preserve their element representation
  and recover their bound from the actual initializer instead of using the
  boxed-array runtime ABI.
- Named source functions used as callbacks now lower through a closure adapter,
  preserving the native calling convention across parameters and record fields.
- `std.fs.append_text` preserves line-feed bytes on Windows by opening its
  stream in binary append mode, matching `read_text` and `write_text`.

- Tape-helper inlining now permits `return` only as the callee's outer terminal
  statement; returns nested in branches stay isolated and cannot escape into a
  caller during differentiable lowering.
- Native closures correctly unbox captured records before field access instead
  of interpreting the tagged runtime wrapper as the record allocation.
- Reverse-mode tape identity now crosses loop back-edges and safe helper
  boundaries ending in `return expr`, so loop-accumulated gradients remain
  differentiable on native and interpreter backends.
- Native task-group lowering now defines every emitted SSA value, including
  programs that import `std.async` without directly using task groups.
- Native spawn trampolines now release boxed capture environments on both normal
  completion and cancelled-entry paths.
- Runtime RC cleanup now releases mutex payloads and task-group payloads,
  including cancellation/join before a task-group allocation is freed.

---

## [1.0.0-rc1] — Tooling & Editor Support

### Added

- **LSP Semantic Tokens** — registers `"semanticTokensProvider"` capability in `src/lsp.rs` and implements a full delta-encoding stream covering keywords, contextual constructs, literals, and AST-resolved user definitions for rich syntax highlighting across Neovim, Helix, Emacs, and VS Code.
- **LSP Document Highlights** — registers `"documentHighlightProvider": true` capability and wires `"textDocument/documentHighlight"` JSON-RPC handler to instantly highlight all occurrences of the identifier under the cursor.
- **LSP Call Hierarchy** — registers `"callHierarchyProvider": true` capability and implements `"textDocument/prepareCallHierarchy"`, `"callHierarchy/incomingCalls"`, and `"callHierarchy/outgoingCalls"` request handlers with full AST walks to generate incoming/outgoing call graphs.
- **DAP Conditional Breakpoints** — advertises `"supportsConditionalBreakpoints": true` in `src/dap.rs` and propagates conditions configured in `setBreakpoints` to `DebugSession` for conditional pause evaluations.

### Tests

- Target integration tests in [lsp_features_v061.rs](../tests/lsp_features_v061.rs) verifying semantic token delta-encoding, call hierarchy preparation, and document highlight reference resolution.
- Target integration tests in [debugger_conditional_breakpoints.rs](../tests/debugger_conditional_breakpoints.rs) asserting conditional breakpoint pauses with loop variable snapshots.

---

## [1.0.0-rc1] — Performance & Security

### Added (1.0.0-rc1)

- **Security audit infrastructure** (`src/security.rs`) — `SecurityPolicy` with
  per-capability allow/deny flags (fs_read, fs_write, network, ffi, process),
  allowlists and blocklists, resource limits (max_file_write_bytes, max_open_files,
  max_connections). Path validation detects traversal attacks, null byte injection,
  and Windows device name abuse. Audit logging records every security-relevant
  operation with timestamps.
- **Reference-counting GC** — C runtime implements side-table reference counting
  (`iris_retain`, `iris_release`) with deep-free semantics for strings, lists,
  maps, options, and results. `iris_gc_collect` sweeps zero-count entries.
  `iris_gc_stats_allocated` / `iris_gc_stats_freed` expose statistics.
- **Copy propagation pass** (`CopyPropPass`) — eliminates duplicate `ConstInt`
  and `ConstFloat` definitions across blocks, with transitive chain resolution.
  Reduces register pressure and enables further DCE.
- **Loop-invariant code motion** (`LicmPass`) — computes dominators, detects
  natural loops via back edges, and hoists pure loop-invariant instructions to
  the loop preheader. Full CFG analysis with iterative dataflow.
- **Benchmark suite expansion** — six new real-world benchmarks: binary search,
  tree traversal, hashmap insert/lookup, Collatz conjecture, Sieve of
  Eratosthenes, and Simpson's rule numerical integration (12 total).
- **Profiler** (`iris profile <file>`) — per-function timing, call counts,
  instruction counts, folded-stack format for flamegraph.pl / speedscope,
  built-in SVG flame graph generator, human-readable summary table.
  CLI options: `--svg`, `--folded`.
- **Sandboxed FFI** — C runtime mirrors Rust-side security policy with
  `iris_sandbox_set_policy`, `iris_sandbox_check_fs_read/write`,
  `iris_sandbox_check_network`, `iris_sandbox_check_ffi`. Default-deny when
  sandbox is active.

### Changed (Unreleased)

- **Compiler pipeline** — now includes `CopyPropPass` (after `StrengthReducePass`)
  and `LicmPass` (after `OpExpandPass`) in all pipeline paths including
  `compile_to_module`.
- **CLI** — added `profile` subcommand.

### Tests

- 36 new integration tests in `v0_6_0_performance_security.rs` covering security policy, path
  validation, audit logging, profiler lifecycle / flame graphs / edge cases,
  CopyPropPass constant dedup, LicmPass safety, full pipeline integration,
  pass manager with all v1.0.0-rc1 passes, and benchmark file existence.

---

## [1.0.0-rc1] — ML & Compute

### Added (Unreleased)

- **Real tensor runtime** — `IrisTensor` struct in C runtime with 30+ functions:
  create, reshape, transpose, element-wise ops, matrix multiply, reductions
  (sum, mean, max, min), unary ops (relu, sigmoid, tanh, exp, log, sqrt, abs),
  print, and memory management.
- **General einsum engine** — interpreter implements full Einstein summation
  notation with arbitrary subscript strings; handles dot products, matrix
  multiply, batched matmul, transpose, trace, and arbitrary contractions.
- **Tensor codegen** — LLVM IR, LLVM stub, and CUDA backends dispatch real
  tensor operations: einsum (with matmul fast-path), unary, reshape, transpose,
  reduce. SIMD-friendly loop nests for x86/ARM.
- **Reverse-mode automatic differentiation** — tape-based backpropagation via
  three new IR instructions (`TapeRecord`, `Backward`, `TapeGrad`). Supports
  17 operations: add, sub, mul, div, neg, sin, cos, exp, log, sqrt, relu,
  sigmoid, tanh, pow, abs, identity, chain rule. Full topological-sort gradient
  propagation in the interpreter.
- **Enhanced sparse tensor ops** — `Sparsify` converts both arrays and dense
  tensors to sparse (index, value) pairs; `Densify` reconstructs dense arrays
  from sparse representation. C runtime provides `iris_tensor_sparsify`,
  `iris_sparse_to_tensor`, `iris_sparse_dot`, `iris_sparse_nnz`.
- **48 new tests** — 24 tensor tests (tensor_runtime_operations.rs), 17 reverse-mode AD tests
  (reverse_mode_automatic_differentiation.rs), 7 sparse tensor tests
  (sparse_tensor_operations.rs).

### Changed

- **ONNX binary export** — already functional from prior work; verified with
  8 passing tests.
- **GPU/CUDA backend** — updated codegen dispatch for all tensor op variants.
- **SIMD codegen** — auto-vectorization paths verified for tight loops.

---

## [Unreleased] — targeting v0.3.0

### Fixed

- **Closure codegen** — rewrote lambda calling convention in LLVM backend: all
  lambdas now use uniform `(ptr %env, params...)` signature with capture
  extraction preamble at entry, fixing crashes for basic closures, captured
  variables, and higher-order function usage. Replaced stub
  `iris_call_closure` runtime function with proper `iris_closure_fn()` and
  `iris_closure_get_capture()` helpers.
- **List sort** — replaced bubble sort with stable O(n log n) merge sort in the
  C runtime.
- **Native concurrency** — three bugs fixed:
  - `ChanRecv` now properly unboxes the pointer returned by `iris_chan_recv()`
    to extract the i64 value.
  - `spawn` now passes captured variables to the trampoline function so spawned
    closures can access parent-scope bindings.
  - `println` / `print` / `eprintln` are now lowered as built-in `Print`
    instructions instead of generic calls, fixing "unresolved Infer" type errors
    when their return values were used in expressions.
- **TCP networking** — replaced stub TCP instruction handlers in the interpreter
  with real TCP calls (`TcpStream::connect`, `TcpListener::bind`, `accept`,
  `read`, `write`, `close`) via the existing `tcp_store` module.

### Added (0.2.0)

- `ROADMAP.md` with milestones v0.3.0 through v1.0.0 and beyond.
- `STABILITY.md` — feature-tier classification (Tier 1 Stable through Tier 4
  Experimental) and 12 stability milestones for v1.0 gate.
- `SPEC.md` — draft language specification covering syntax, semantics, type
  system, builtins, concurrency model, tensor ops, module system. Finalized for
  v0.3.0 (removed "Draft" label, fixed function type grammar, added
  implementation notes).
- Fuzz testing infrastructure — targets for lexer, parser, lowerer, and
  compiler; seed corpus of 18 `.iris` programs; CI job for continuous fuzzing.
- Benchmark CI — structured result collection, baseline comparison with ≥15%
  regression detection.
- **236 unit tests** for lexer, parser, IR types, IR instructions, pass manager,
  error formatting, diagnostics (byte-to-line-col, render_error, error codes,
  span underlines, colored output, help hints).
- **1050+ integration tests** across 128 test phases covering the full compiler
  pipeline from parsing through codegen and evaluation.
- VS Code extension v0.3.0 — syntax highlighting, snippets, theme,
  configuration, README.
- Built-in function return types registered in lowerer `fn_sigs` for all
  standard builtins (`println`, `sleep_ms`, `random_i64`, `random_f64`, `len`,
  `assert`, `assert_eq`, etc.).

### Improved

- **Error diagnostics** — `render_error` now includes:
  - Error codes (`[E0001]`, `[E0100]`, etc.) in every diagnostic.
  - Full span underlines (`^^^^^^^^`) instead of single-character carets.
  - Optional filename display via `render_error_with_file`.
  - ANSI-colored output via `render_error_colored` / `render_error_colored_with_file`
    with bold-red errors, bold-blue line numbers, bold-green help notes.
  - Contextual help hints for common mistakes (e.g. `@` → "decorators not
    supported", `#` → "use // for comments", `struct` → "use record", `enum`
    → "use choice", `match` → "use when", `import` → "use bring").
  - CLI automatically uses colored output when stderr is a terminal.

---

## [0.2.0] — 2026-03-03

### Added

#### Builtins (60+)

- **HTTP** — `http_get`, `http_post`
- **JSON** — `json_stringify`, `json_parse`
- **Regex** — `regex_match`, `regex_find_all`, `regex_replace`
- **DateTime** — `datetime_now`, `datetime_timestamp`, `datetime_format`
- **OS / System** — `cwd`, `list_dir`, `mkdir`, `remove_file`, `path_join`,
  `env_get`, `env_set`, `exec_cmd`, `pid`, `exit_code`, `type_of`
- **Crypto** — `sha256`, `hash`, `hex_encode`, `hex_decode`, `base64_encode`,
  `base64_decode`
- **Random** — `random`, `random_range`, `uuid`
- **Functional list ops** — `list_map`, `list_filter`, `list_reduce`,
  `list_any`, `list_all`, `list_zip`, `list_enumerate`, `list_flatten`,
  `list_unique`, `list_reverse`, `list_sorted`, `list_sum`, `list_min`,
  `list_max`
- **Collections** — deque, sorted set, bitset, heap, queue
- **String extras** — `str_pad_left`, `str_pad_right`, `str_chars`,
  `str_bytes`, `str_count`, `char_at`
- **Math constants** — `math_pi`, `math_e`, `is_nan`, `is_inf`
- **Concurrency extras** — `chan_try_recv`, `chan_len`, `select`, `timeout`,
  `thread_count`, `atomic_load`, `atomic_store`, `atomic_add`

#### SQLite

- Full-stack database operations: `db_open`, `db_exec`, `db_query`, `db_close`
  — parser, interpreter, LLVM codegen, C runtime (bundled via rusqlite).

#### FFI

- **C FFI** — `ffi_open`, `ffi_call_i64`, `ffi_call_f64`, `ffi_call_str`,
  `ffi_call_void`, `ffi_close`
- **Python FFI** — `python_eval`, `python_exec`, `python_call`,
  `python_version`
- **Rust FFI** — `rust_lib_open`, `rust_call_i64`, `rust_call_f64`,
  `rust_call_void`

#### Standard Library (25 modules)

- `math`, `string`, `fmt`, `fs`, `json`, `csv`, `http`, `time`, `crypto`,
  `ffi`, `os`, `testing`, `log`, `iter`, `set`, `queue`, `heap`, `deque`,
  `kv` (SQLite-backed), `table`, `dataset`, `dataframe`, `path`, `async`,
  `bitset`

#### Package Manager

- `iris pkg init/add/remove/install/build/run/list` — project scaffolding,
  dependency management, registry interaction.

#### LSP Enhancements

- AST-based hover (works even when compilation fails).
- Built-in and keyword hover documentation.
- Code actions: missing-semicolon quickfix, type-mismatch cast, add doc
  comment, rename to snake_case, remove redundant semicolons, wrap in
  if-condition.
- Best-practice diagnostics: BP001–BP006 (long function, missing doc, too many
  params, non-snake_case, empty body, double semicolons).
- Inlay hints, find references, rename support, diagnostic codes.

#### DAP Debugger Enhancements

- Step-back, step-over/into/out.
- Conditional breakpoints, hit counts, log-points.
- Richer stack traces with source info, loaded sources, exception info.
- Variable mutation, restart, pause.
- Debug-console completions, exception breakpoint filters.

#### REPL Enhancements

- Colored prompts, timing display, input history.
- Commands: `:ir`, `:time`, `:history`, `:clear`, `:reset`, `:bring`.

#### Tooling & Infrastructure

- Verbose `iris --version` — GCC-style output with git commit, branch, build
  date, target, host, profile, rustc version.
- Binary output naming — `hello.iris` → `hello.exe` / `./hello`.
- Incremental compilation cache infrastructure.
- Benchmark suite — factorial, fib, list, matrix, sort, string benchmarks.
- ARM64 CI — cross-platform CI on x86_64 + ARM64 (Linux, Windows, macOS).

#### Installers

- **Windows** — portable `.zip`, WiX `.msi`, Inno Setup `.exe` (bundles
  LLVM/clang, lld, MinGW ucrt64 sysroot).
- **Linux** — curl one-liner, `.deb`, `.rpm`, AppImage.
- **macOS** — curl one-liner, `.pkg`, `.dmg`.

#### VS Code Extension 0.2.0

- Status bar with version tooltip, Show Version Info command.
- Server menu (restart/stop LSP).
- LSP best-practice diagnostics and code actions.
- Inlay hint settings, timing on run.
- Updated TextMate grammar for all new builtins and types.
- New snippets for FFI, concurrency, error handling.

### Changed

- **C runtime rewrite** — now uses clang + lld exclusively (removed GCC/MSYS2
  dependency).
- **Build metadata** — `build.rs` captures git hash, branch, dirty flag, build
  date, rustc version, target/host/profile/opt-level.
- Error recovery improvements in parser.

### Changed (license)

- License changed from MIT to GPL-2.0-or-later.

---

## [0.1.0] — 2026-02-28

### Added

#### Core Language

- **Lexer** — tokenizer for `.iris` source files.
- **Parser** — recursive-descent parser producing AST.
- **SSA IR** — block-parameter SSA (MLIR-style), no phi nodes.
- **Lowerer** — AST → IR lowering with lambda-lifting for closures.
- **Pass pipeline** — Validate, TypeInfer, ConstFold, OpExpand, DCE, CSE,
  ShapeCheck, Inline, LoopUnroll, StrengthReduce, Exhaustive, GcAnnotate.
- **Tree-walking interpreter** — `iris run` / `--emit eval`.

#### Type System

- Primitives: `i32`, `i64`, `f32`, `f64`, `bool`, `str`.
- Composite: `tensor<T, shape>`, `list<T>`, `map<K,V>`, tuples, arrays.
- Records (`record`), enums (`choice`) with variant payloads.
- Generics — `def identity[T](x: T) -> T` with monomorphization.
- Traits / Impl — `trait Printable`, `impl Printable for Point`.
- Type aliases — `type Matrix = tensor<f64, [3, 3]>`.
- Function types — `fn(i64) -> i64`.
- `option<T>`, `result<T,E>`, `?` operator.

#### Control Flow & Pattern Matching

- `if/elif/else`, `for`, `while`, `break`, `continue`, `return`.
- `when` (pattern matching) with guards, range patterns, tuple destructuring.

#### Closures & Functions

- Lambda expressions — `|x: i64| x * 2`.
- Default parameters — `def greet(name: str = "world")`.
- Global constants — `const PI: f64 = 3.14`.

#### Concurrency

- `channel<T>`, `spawn`, `par for`.
- `async/await`, `atomic<T>`, `mutex<T>`.

#### ML Features

- Automatic differentiation — `grad<T>` dual numbers, `@differentiable`.
- Sparse tensors — `sparse<T>`, `sparsify`, `densify`.

#### Strings

- F-string interpolation — `f"Hello, {name}!"`.
- Builtins: `len`, `concat`, `split`, `join`, `contains`, `starts_with`,
  `ends_with`, `trim`, `to_upper`, `to_lower`, `repeat`, `find`, `slice`,
  `str_replace`, `str_reverse`.

#### Math Builtins

- `sin`, `cos`, `tan`, `exp`, `log`, `sqrt`, `abs`, `pow`, `min`, `max`,
  `clamp`, `floor`, `ceil`, `round`.

#### I/O

- `print`, `read_line`, `read_i64`, `read_f64`.
- TCP/network instruction lowering (interpreter).

#### Code Generation

- `--emit ir|llvm|eval|binary|onnx|cuda|simd` (stubs for ONNX/CUDA/SIMD).
- LLVM IR codegen — target triples, string globals, 70+ runtime declarations.
- Native binary compilation — `iris build` via clang.

#### Module System

- `bring std.math`, `pub def`, multi-file compilation.

#### FFI

- `extern def` for C function declarations.
- GC refcounting basics.

#### Tooling

- **REPL** — `:help`, `:env`, `:type`, `:quit`.
- **LSP** — hover, completions, diagnostics, go-to-definition, document
  symbols, signature help, formatting.
- **DAP** — breakpoints, step, variables, evaluate.
- **CLI** — `iris run`, `iris build`, `iris repl`, `iris lsp`, `iris dap`.

#### VS Code Extension 0.1.0

- Syntax highlighting (TextMate grammar).
- LSP integration, DAP debugger integration.
- Commands: Run File (Ctrl+F5), Build Binary, Open REPL.
- Snippets for common constructs.

---

[Unreleased]: https://github.com/Moon9t/IRIS/compare/v1.0.0-rc1...HEAD
[1.0.0-rc1]: https://github.com/Moon9t/IRIS/compare/v0.2.0...v1.0.0-rc1
[0.2.0]: https://github.com/Moon9t/IRIS/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Moon9t/IRIS/releases/tag/v0.1.0

