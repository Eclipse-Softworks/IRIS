# Known Issues

Defects found by writing new IRIS programs against v1.0.0-rc1 and verifying
their output. Each entry has a minimal reproduction.

## Current open limitations (2026-12-26)

The numbered entries below are a chronological engineering log and mostly mark
resolved defects. An entry's own limits stand at its end. They were gone through on
2026-12-26. Many were lifted, and those say so. The larger ones that remain are listed
here, the small ones only in their entries. Not every one of those was run again.

**Needs hardware or a system that was not at hand**

- **macOS and Linux:** the last checks there were made before this release candidate's
  final changes. ROS 2 has never been built on macOS (#74).
- **Boards:** the Arduino Uno profile (numbers and control flow without loops) was
  tested on a board. Loops and fixed arrays are refused for it, because of LLVM's AVR
  back end (#70). Cortex-M and ESP32 images are built and simulated, not run on a board.
- **GPU:** the code made for `--gpu cuda` is compiled and run on the CPU in tests. No
  kernel has run on an NVIDIA GPU. TensorRT is the same.
- **Robots:** a simulated robot has been driven over ROS 2, no real one (#74).

**Deliberate**

- **Program state** has no lock. Two threads that could get in each other's way are
  refused (#73, #328).
- **`drop`** is placed when the program is compiled. It does not run for a value left in a
  channel or a mutex, for one given to a task that never runs, or for program state at
  the end of the program (#218). Their memory is given back.
- **Async tasks** are cooperative and stay on their thread (#72).
- **Regular expressions** have no back-references and no look-around, which keeps their
  running time in proportion to the text (#249).
- **Compact choices** (trees that a program only builds, reads and drops) may take 8 GB
  in each thread; beyond that a native program stops with "out of memory". Their memory
  is used again, and goes back to the system when the thread ends. To see whether a fault
  comes from them, compile with `IRIS_NO_COMPACT_CHOICES=1`: every choice is an ordinary
  value then, and trees take longer and more memory.
- **`input_bytes` on Windows** keeps a file of 8 MB or more in use while its list is
  there: nobody can shorten or replace the file meanwhile.
- **Generic functions** are checked for each type they are used with (#211), and a
  generic record that only a result mentions needs an annotation (#14).
- **`iris evolve-unrestricted`** leaves out every safety gate, as its name says.

**Tools**

- **The interpreter** is the reference, not the fast way to run a program: see the
  measurements further down. `iris repl` and `iris profile` use it (#303, #304).
- **Debugger:** stepping back works in interpreted and in native sessions. A native one
  runs the program again up to the line before, so what the program did outside itself is
  done twice, and it has to do the same again. It needs GDB 14 or later and a program
  that the session started; only the first thread can go back (#304).
- **`std.meta`** needs the compiler, so a native program reports that it is unavailable.
- **`iris evolve-serve`:** the set of gateways is fixed when the service starts, and
  state that holds a function, a channel, a task or a tensor needs a contract to be
  carried over (#76, #73).
- **The first start** of a new program takes longest. Windows checks every new program,
  about 0.7 s here, and far longer when its online check is slow: 24 s was seen on
  2026-12-26 (#319).

**Security**

- `--sandbox` and the security policy cover what goes through the IRIS runtime: files,
  databases, sockets, processes, Python and calls into C. Native code that is linked in
  from elsewhere needs the operating system's worker sandbox. That is LPAC on Windows,
  Landlock and seccomp on Linux, and Seatbelt on macOS. Where it is missing, `iris evolve`
  refuses to run.
- An audit head and its key protect the log only if they are kept where the program
  cannot write.
- `transaction_commit` over several files uses a write-ahead log and recovers after a
  crash. It is not one atomic step for a reader that looks in between.

These limits are release-candidate scope, not hidden implementation promises.

The refreshed public learning catalog is in [examples/catalog.json](../examples/catalog.json).
Historical project paths below refer to the former collection retained in Git.
Its direct native checks exposed and now cover scalar fixed-array field layout,
named-function callback ABI, and Windows append newline preservation. See
`tests/native_scalar_array_fields.rs`, `tests/native_named_callbacks.rs`, and
the `examples/06_data/files.iris` catalog test.

Const-generic struct instantiations (`record Array[T, const N: usize]`) and
generic functions propagate concrete const bounds into declared field metadata
(`IrModule::struct_defs`) and runtime `const` bindings across unannotated struct
literals, global `const` arguments, and cross-function `[T; N]` / `Array<T, N>`
calls; non-constant runtime values remain dynamic lists (`list<T>`). See
`tests/const_generics.rs` and `tests/native_scalar_array_fields.rs`.

---

## 1. Named arguments silently evaluate to 0 — **FIXED**

> **Fixed** in `src/lower/mod.rs`. The parser had always collected named
> arguments into `AstExpr::Call::named_args`, but `lower_call` destructured the
> node with `..` and never read that field — so a call written entirely with
> named arguments was lowered with an argument list of length **zero**, and the
> callee read whatever was left in the argument registers.
>
> `lower_call` now takes `named_args` and folds them into positional order
> before any other code inspects `args`, against a new `fn_param_names` table
> built in the same loop as `fn_defaults`. Gaps are filled from parameter
> defaults; a gap with no default is a compile error rather than a short
> argument list. Unknown parameter names, duplicates and
> positional/named collisions all now fail at compile time, with a did-you-mean
> and the declared parameter list. Named arguments on a builtin or extern are
> rejected explicitly, because parameter names are not known for those.
>
> Resolution runs only when `named_args` is non-empty, so purely positional
> calls take exactly the path they always did.
>
> **This defect is the origin of project rule 3.** `tests/test_named_args.iris`
> printed seven values and then `All named arg tests passed!` while every one of
> those values was wrong; it asserted nothing, so it reported success for the
> entire life of the defect. That file now asserts all seven, plus four
> non-commutative cases (`sub(b=1, a=10) == 9`) that would catch a resolver
> which appended named arguments in written order rather than parameter order.
>
> Verified identical on `--emit eval` and `IRIS_FORCE_INTERP=1`.

### Original report

`f(a=1, b=2)` parses and is accepted, but the arguments do not reach the callee.

```iris
def add(a: i64, b: i64) -> i64 { return a + b }

def main() -> i64 {
    val t: i64 = add(a=3, b=4);   // expected 7
    println(to_str(t));           // prints 0
    return 0
}
```

Observed across every form:

| Call | Expected | Actual |
|---|---|---|
| `add(a=3, b=4)` | 7 | **0** |
| `add(b=10, a=5)` | 15 | **0** |
| `add(2, b=8)` | 10 | **2** (only the positional argument arrives) |
| `scale(x=3, y=5, z=2)` | 30 | **0** |
| `add(7, 3)` | 10 | 10 — positional is correct |

Without a type annotation the same call fails at codegen instead:
`use of undefined value '%v0'`.

**Why it was not caught:** `tests/test_named_args.iris` prints results but never
asserts them, so it reports *"All named arg tests passed!"* while every value is
wrong. See issue 4.

**Status:** FIXED.

---

## 2. `str` field in a record inside `result<T, E>` — **FIXED**

> **No longer reproduces**, confirmed 2026-08-16. A record with a `str` field
> constructed inside `ok(...)` and returned as `result<Record, str>` round-trips
> correctly on both backends, and `projects/autonomous_regulator/` — which this
> issue said it blocked — now runs end to end, which also satisfies that item
> of the release gate.
>
> Fixed incidentally by the `MakeStruct` field-store work recorded under #6,
> which made the store take the value's *emitted* type as authoritative. Pinned
> by `a_str_record_field_survives_a_result_round_trip` and
> `the_err_arm_of_a_str_record_result_still_carries_its_message` in
> `tests/when_arm_assignment.rs` so it cannot regress unnoticed.

### Original report

A record containing a `str` field, constructed inside `ok(...)` and returned as
`result<Record, str>`, mis-types the string as `i64` and fails LLVM verification:

```
error: '%v14' defined with type 'i64' but expected 'ptr'
```

Both ingredients are individually well covered — `result<T, str>` appears in 8+
test files and `str` record fields in several more — so this is an interaction
defect, not a missing feature.

Currently blocks `projects/autonomous_regulator/` from running.

---

## 3. Assigning to an enclosing `var` from `when` arms — **FIXED**

> **Fixed** on 2026-08-16. Two defects were stacked here, and the second was
> worse than the one reported.
>
> **The compile failure.** A braced arm body (`{ a = 1; }`) has no tail
> expression, and the fallback for a block with no value returned a bare
> `fresh_value()` — a `ValueId` that no instruction defines. Anything consuming
> it failed validation with "variable '%N' is used before it has been assigned",
> naming an internal SSA value rather than the source. It now emits a real `0`,
> and the same phantom was fixed in three other places (`Mask` bodies,
> `task_group_join`, `task_group_cancel`) where it was latent.
>
> **The silent wrong answer underneath.** With that fixed, `choice` arms
> compiled but produced the *old* value: `lower_when_expr` never threaded
> assigned variables to the merge block, so the assignment was simply lost. The
> option and result paths already threaded them, which is why only `choice` was
> wrong once it compiled. `when c { C.X => { a = 1; } }` left `a == 0`.
>
> The workaround (`when` as an expression) remains better style and is still
> tested, but it is no longer required.
>
> **Tested by** 9 tests in `tests/when_arm_assignment.rs`, including an arm that
> does *not* assign — every predecessor must still supply an argument for the
> merge parameter.

### Original report

```iris
var applied = 0.0;
when decision {
    ok(cmd)     => { applied = cmd.delta_c; }
    err(reason) => { applied = 0.0; }
};
```

fails SSA construction with:

```
error[E0200]: variable '%30' is used before it has been assigned a value
```

**Workaround:** use `when` as an expression and let each arm produce the value:

```iris
val applied = when decision {
    ok(cmd)  => cmd.delta_c,
    err(_)   => 0.0,
};
```

The workaround is also better style. The defect is that the diagnostic points at
an internal SSA value rather than at the assignment.

---

## 4. 104 of 122 `.iris` tests assert nothing — **FIXED**

> **Fixed.** Two separate
> problems were tangled here, and the one that was never stated is the one that
> let the other persist.
>
> **Nothing globbed `tests/*.iris`.** The corpus was never executed by
> `cargo test` at all, so a file could rot indefinitely with no run noticing.
> `tests/iris_corpus.rs` now drives every file through the real CLI. On its
> first run it found three native crashes (`test_methods`, `test_move`,
> `test_pattern_guards`) that hand sweeps had missed, because those sweeps used
> `IRIS_FORCE_INTERP=1`, which bypasses codegen — see #51.
>
> **The backlog is now empty:** `NEEDS_ASSERTIONS` in
> `tests/iris_corpus.rs` contains zero entries, and every runnable positive
> `.iris` corpus file contains an assertion. The number is enforced rather than
> tracked by hand:
>
> | Gate | What it prevents |
> |---|---|
> | `every_iris_test_asserts_or_is_listed` | a **new** non-asserting file joining the backlog unnoticed |
> | `the_needs_assertions_list_is_accurate` | the backlog list drifting out of date once a file is converted |
> | `every_iris_test_runs` | a corpus file rotting without CI noticing |
> | `negative_tests_still_fail` | a negative test silently starting to pass, i.e. losing the check it guards |
> | `the_known_broken_list_is_accurate` | the debt register describing a state that is no longer true |
>
> The last of those failed on its first run — `test_adaptive.iris` was listed as
> broken but runs natively — which is the register doing its job on day one.
>
> Files that intentionally fail or require unavailable external fixtures remain
> in the separate `MUST_FAIL` and `KNOWN_BROKEN` debt registers; they are not
> counted as assertion-backed positive tests.

### Original report

Most `.iris` tests print results without asserting them. They pass whenever the
program compiles and exits 0, regardless of whether the output is correct.

```
total .iris tests:                        122
with no assert and no failure return:     104
```

This is the root cause of issue 1 reaching a release candidate, and it means a
green `.iris` suite currently demonstrates *"compiles and does not crash"* rather
than *"computes the right answer."*

**Recommended fix:** require every `.iris` test to either call `assert(...)` or
return a non-zero code on mismatch. Converting the existing 104 is mechanical and
would likely surface further defects of the same class as issue 1.

---

## 5. Tail-call optimisation is interpreter-only — **FIXED (superseded by #35)**

> **Fixed** on 2026-08-16. The framing here was wrong in both directions, which
> is why #35 was raised separately and carries the real account.
>
> TCO was not "interpreter-only" — it did not exist *anywhere*. The interpreter
> had no such optimisation either; `test_tco.iris` only passed because the depth
> limit used to be 5,000 and it genuinely built 50,000 frames. Meanwhile deep
> recursion often *did* survive natively, because clang applies its own
> tail-call optimisation to the emitted IR.
>
> `TailCallPass` now does it as an IR transformation, so the property belongs to
> the language rather than to whichever backend happens to be running. See #35
> for the transformation, the measurements and the remaining limit.

**Original report:** `tests/test_tco.iris` states it exercises TCO "in the
interpreter". There is no `musttail` in codegen, so deeply recursive functions
can still overflow the stack in native binaries. The capability should not be
described without that qualification.

---

## 6. Record with an enum field, returned from a function — **FIXED**

> **Fixed** in `src/codegen/llvm_ir.rs`, `MakeStruct` field stores. The store now
> takes the value's *emitted* type as authoritative and coerces to the slot type
> (`inttoptr` / `ptrtoint`) when they disagree. Verified: store, read-back and
> `when` dispatch on the field all work natively, including alongside `str`
> fields and inside a `list`. `examples/08_fleet_service` builds natively as a
> result. The original report follows.

A record containing a `choice`-typed field produces invalid LLVM IR when it is
returned from a function. The enum tag is an `i64` but the struct slot is
emitted as `ptr`.

```iris
choice K { A, B }
record R { k: K, n: i64 }
def mk() -> R { return R { k: K.A, n: 1 } } // <- the trigger
def main() -> i64 { val r = mk(); assert(r.n == 1); return 0 }
```

```
module.ll:357:13: error: '%v0' defined with type 'i64' but expected 'ptr'
  store ptr %v0, ptr %sgep2_0, align 8
```

Constructing the same record **inline** is fine — only the function-return path
fails, which is why this hides easily:

```iris
def main() -> i64 { val r = R { k: K.B }; return 0 }   // compiles and runs
```

**Severity is higher than it looks.** Modelling a domain with `choice` and
storing it in a record is the ordinary way to make illegal states
unrepresentable, so this blocks idiomatic domain modelling in any natively-built
program. `examples/08_fleet_service` hits it and currently runs under the
interpreter only.

Same family as issue 2 — a record-field type mismatch in codegen.

**Status:** FIXED.

---

## 7. Record field typed by a *brought* module's record — **FIXED**

> **Fixed** on 2026-08-23:
> 1. Struct literal type inference in `src/lower/mod.rs` was gating type parameter substitution on `pfields.is_empty()` without checking whether the struct was actually declared as a generic template (`generic_struct_names`). Non-generic records whose fields held imported records (like `RunningStats`) were falsely mangled into monomorphized copies (`%Holder__ais__RunningStats`).
> 2. `lower_module` struct registration was updated to a two-pass architecture, pre-registering all struct names into `module.struct_defs` before lowering field types. This ensures cross-module record field lookups (`resolve_brought_name`) always resolve to their mangled struct definitions regardless of file ordering.
> 3. Verified by `tests/test_issue7_brought_record_field.iris` across both interpreter and native backends.
> 4. The second pass now replaces the empty placeholder for generic templates.
>    Using `add_struct_def` there rejected the placeholder as a duplicate and
>    silently left generic records with zero fields; the corpus caught this in
>    heap, nested-generic, and container-generic fixtures.

### Original report

A record whose field type comes from another module is mangled as though the
record were generic over that field.

```iris
bring std.ais
record Holder { s: RunningStats, n: i64 }
def make() -> Holder { return Holder { s: running_stats_new(), n: 0 } }
```

```
type error in function 'make' —
  type mismatch: %Holder__ais__RunningStats vs %Holder -- Return value %2
```

This blocks composing your own types over stdlib types, which is what building
anything real requires. Workaround: inline the fields you need as scalars.

**Status:** FIXED.

---

## 8. `==` on two enum values is unsupported — **FIXED**

> **Fixed** in `src/interp/mod.rs`: the binop match gained `CmpEq`/`CmpNe` arms
> for `Enum`. `IrValue` already implemented `PartialEq` structurally for every
> aggregate; the arm was simply missing, so the comparison fell through to
> "unsupported binop" at *runtime*. Verified identical on both backends across
> equal, unequal and bound-variable cases.
>
> Note the failure mode this removes: an untested branch containing an enum
> comparison would compile, ship, and abort in production.
>
> The original report follows.

### Original report

```iris
choice Health { Nominal, Degraded }
assert(Health.Nominal == Health.Nominal);
```

```
error[E0404]: [runtime error] type error —
  unsupported binop CmpEq on Enum(3, []) and Enum(3, [])
```

Comparison must go through `when`. The idiomatic workaround is to define
equality on a rank function:

```iris
def health_rank(h: Health) -> i64 { return when h { Health.Nominal => 0, Health.Degraded => 1 } }
def health_eq(a: Health, b: Health) -> bool { return health_rank(a) == health_rank(b) }
```

**Status:** open. Note the error arrives at *runtime*, not compile time, so an
untested branch ships broken.

---

## 9. `pub bring` does not re-export types — **FIXED**

> **Fixed** on 2026-08-23: `resolve_unqualified_name` and `resolve_brought_name` in `src/lower/mod.rs` were updated to include `module.struct_defs`, `module.enum_defs`, and `module.type_aliases` in the transitive fallback scan for `*__name`, while respecting `CURRENT_PRIVATE_ITEMS` to enforce `pub` visibility. Downstream importing modules can now cleanly access re-exported `record`, `choice`, and `type` definitions for type annotations, constructors, and pattern matching. Verified by `tests/test_issue9_pub_bring_types.iris`.

### Original report

`pub bring "types.iris"` re-exports public *functions* but not `record` or
`choice` declarations, so a downstream file cannot name them and fails with
`cannot find 'Health'`. Every file that names a type must bring its defining
module directly. Brings are de-duplicated, so this is safe, just verbose.

**Status:** FIXED.

---

## 10. Effect clauses and traits — **FIXED (declaration half)**

> `def read(self) -> i64 effect io` inside a `trait` was a **parse error**, so a
> trait had no way to state the effect bound its implementations must respect.
> `parse_trait_def` went straight from the return type to looking for `{`.
>
> It now parses the clause exactly as `parse_function` does and stores it on a
> new `AstTraitMethod::effects`. Verified on both backends.
>
> **Still open:** the stored bound is not yet *checked* against implementations,
> and 10b (a cross-module trait impl treated as `pure`) is untouched.

### Original report

**10a. The parser rejects an `effect` clause on a trait method declaration.**

```iris
trait Summarise {
    def summarise(self: Self) -> str effect io, alloc   // syntax error
}
```

So a trait cannot state the effect bound its implementations must respect —
which is precisely where such a bound is most useful.

**10b. A cross-module trait impl is treated as `pure`.** An impl reached through
a `bring` is mangled to `types__Summarise__types__Device__summarise`, and the
effect checker's caller-row lookup misses that name, so every effectful call
inside reports a spurious `E0302`:

```
error[E0302]: function `to_str` requires effects `alloc, io`
  but caller `types__Summarise__types__Verdict__summarise` has effects `pure`
```

Writing `effect io, alloc` on the impl is accepted by the parser but does **not**
silence it — evidence that the declared row never reaches the inferred map.
Harmless today (stderr only, exit 0) but it becomes a false build failure under
`--strict-effects`.

**Status:** open.

---

## 11. `test_autodiff_determinism_profiling` is flaky — **FIXED**

> The test asserted `std_dev < 100.0` microseconds across 1000 timed
> iterations, which measures the host's scheduler rather than the code. On this
> two-core machine it failed roughly one run in three, which is why the standing
> rule "diff failure names, never totals" existed: the suite's totals were not
> comparable between runs.
>
> The deeper problem is that a test named *determinism* asserted nothing about
> determinism, and nothing about correctness either — a version that always
> returned `0.0` would have passed every time it was fast enough.
>
> **Rewritten** to assert what the name promises: all 1000 runs must produce a
> **bit-identical** gradient (comparing `to_bits`, so a stray `-0.0` or `NaN`
> is caught), and that gradient must equal `y + cos(x)`, the true derivative of
> `x*y + sin(x)`. The correctness assertion passed first time, so the autodiff
> was right all along — it simply had nothing checking it.
>
> Timing is now reported rather than asserted, apart from a sanity bound three
> orders of magnitude looser than scheduling noise, which still catches a real
> performance collapse. 5 of 5 runs pass where the old version failed 1 in 3.
>
> A test that fails for reasons unrelated to the code is worse than no test: it
> trains readers to ignore red.

### Original report

The test asserts that the standard deviation of 1,000 timed autodiff runs is
under 100 µs (`tests/autodiff_determinism.rs:192`). On a 2-core laptop under
normal scheduling it swings wildly:

```
run 1: ok
run 2: FAILED — Standard deviation is too high: 354.7619 microseconds
run 3: FAILED
```

Three consecutive runs of the *same binary*, no code change between them.

**Why it matters beyond the noise:** it makes the suite total non-reproducible,
so a run of 34 failures versus 35 cannot be read as an improvement without
diffing the failure *names*. It briefly looked as though an unrelated change had
fixed an autodiff test.

Wall-clock variance on a scheduled OS is not a property of the compiler. The
assertion should either be removed, moved behind an explicit benchmark feature,
or rewritten to measure instruction counts rather than elapsed time.

**Status:** open.

---

## 12. `atomic_add` inside a `par for` segfaults natively — **FIXED**

> **Fixed** in `src/codegen/llvm_ir.rs`, three sites. Root cause: `IrInstr::ParFor`
> carries the lambda-lifted body's captures in `args`, and codegen destructured it
> with `..` — the captures were never passed. The lowerer emits
> `__par_body_N(loop_var, cap0, cap1, …)` while the runtime can only call
> `fn(int64_t i, void* env)`, so every capture parameter read an uninitialised
> register.
>
> The fix packs the captures into a closure environment with the same
> `iris_make_closure` helper closures already use, passes it as the runtime's
> long-present 4th argument (`void* arg` — the C side always had it; codegen
> simply never supplied it), gives `__par_body_*` the matching
> `(i64 %var, ptr %env)` signature, and unpacks them in the entry block.
>
> A second defect surfaced during the fix: the capture-extraction fallback
> returned the *boxed* `IrisVal` unchanged, so `iris_atomic_add` received the
> wrapper rather than the atomic. It now routes through
> `runtime_unbox_helper_for_type`, which already covered every heap kind.
>
> Verified natively: single capture, multiple captures of mixed kinds, and
> correct values (16 iterations × step 3 = 48), matching the interpreter.
> `examples/08_fleet_service` uses the parallel-counter idiom directly.
>
> The original report follows.

Each construct works on its own; only the combination crashes.

```iris
def main() -> i64 {
    var t = atomic(0)
    par for i in 0..4 { atomic_add(t, 1); }
    assert(atomic_load(t) == 4);
    return 0
}
```

```
JIT/Native execution failed (falling back to interpreter):
  runtime error (exit exit code: 0xc0000005)
```

`0xc0000005` is an access violation. Isolated by bisection:

| Program | Native |
|---|---|
| `atomic_add` outside any loop | works |
| `par for` with no atomic in the body | works |
| `atomic_add` **inside** `par for` | **segfault** |

The interpreter computes the right answer in all three, so `--emit eval` masks
it via the fallback — the failure is only visible in the warning line, or in a
`iris build` binary.

Likely the atomic handle is not being captured correctly into the parallel
body's closure environment. This is the same shape as the counter idiom in most
parallel code, so it is worth fixing before `par for` is presented as usable.

**Status:** open. `examples/08_fleet_service/main.iris` works around it by
exercising `par for` and atomics separately.

---

## 13. `pub` is not enforced across module boundaries — **FIXED**

> Three more ways past `pub` were closed on 2026-12-24; see #226.
>
> **Fixed** on 2026-08-16. The design the original report asked for was mostly
> present already: `mangle_module_symbols` renames every brought symbol to
> `module__name` and rewrites the defining module's own references to the
> mangled name directly. Internal calls therefore never go through name
> resolution and only *cross-module* references do, so visibility can be
> enforced in one place without reconstructing the module boundary.
>
> `resolve_unqualified_name` now refuses a `prefix__name` candidate when the
> item is not `pub`. Note there are **two** resolution paths, and fixing only
> the obvious one changed nothing: a fallback below it scans every signature for
> any `*__name` suffix to support transitive brings, and that is what was
> actually resolving the private call.
>
> Two false starts worth recording, because both failed *silently*:
>
> * A `thread_local` for the private set never fired — compilation runs on a
>   spawned thread (`lib.rs` gives it a larger stack), so the mangling and the
>   resolution are on different threads and the set read back was always empty.
> * Clearing that set per compilation broke it a second way: the merged AST is
>   cached, so a later compilation reuses it *without* re-mangling, leaving the
>   set empty again.
>
> The visibility set is therefore carried **on the merged AST** and published to
> the lowering thread when lowering begins. That is correct under a cache hit
> and safe when tests compile concurrently.
>
> The diagnostic names the cause rather than only the symptom:
>
> ```text
> error[E0100]: cannot find 'secret' - this variable or function is not defined...
>   help: 'secret' is defined in module 'utils' but is not marked `pub`, so it is
>         not visible here. Add `pub` to its definition to export it.
> ```
>
> `format_undef` no longer wraps a sentence-length suggestion in
> "did you mean '...'?", which read as nonsense.
>
> **Limit, stated:** traits are not covered, because `AstTraitDef` carries no
> `is_pub` — a trait cannot currently be declared private, so there is nothing
> to enforce. Functions, records, choices, consts and type aliases are.
>
> Verified: `test_bring_file_private_not_visible` passes — it was the **only**
> failing test in the suite — and the other 7 module tests, exercising `pub`
> functions, records, consts and transitive brings, still pass. No stdlib module
> declares a non-`pub` item, so nothing there relied on the old behaviour.

### Original report

A non-`pub` function in a brought module is callable from the importing module.

```iris
// utils.iris
def secret(x: i64) -> i64 { return x + 100 } // no `pub`

// main.iris
bring "utils.iris"
def f() -> i64 { return secret(0) }     // compiles; should not
```

`tests/module_system_..._visibility_...rs::test_bring_file_private_not_visible`
expects an error and does not get one.

**Why this is not a small fix.** Brought modules are merged into a *single flat
AST* — `merge_dep` in `src/compiler.rs` and the equivalent in
`compile_multi_to_ast`, whose comment says "Merge all functions (including
internal ones)". Simply dropping non-`pub` items would also break the defining
module's own internal calls, since after the merge there is no module boundary
left to distinguish them.

Doing it properly needs per-item module provenance plus a visibility check at
each call site (or module-qualified renaming of private items with rewriting of
only the defining module's references). `is_pub` is already parsed and stored on
every AST item, so the information exists; the enforcement does not.

**Status:** open. Treat `pub` as documentation of intent, not an access control.

---

## 14. A type parameter used only in the return type needs an annotation — **by design**

```iris
val s = set_new()              // error: cannot infer type parameter `T`
val s: Set<str> = set_new()    // fine
```

IRIS runs type inference *after* lowering, so a generic call is monomorphised
before anything downstream could constrain it. A parameter that no argument
mentions therefore has to come from the binding annotation.

As of this session the monomorphiser does consult that annotation (it unifies
the declared return type against the expected type), and an unconstrained
parameter is reported as:

```
cannot infer type parameter `T` for `set_new` — no argument mentions it,
so annotate the binding (e.g. `val x: Set<...> = set_new(...)`)
```

Previously it produced the struct name `%set__Set__set__Set__T`, which is
defined nowhere, and surfaced much later as an opaque pass failure.

This mirrors Rust's "type annotations needed" for `let s = HashSet::new();`.
The difference is that Rust can recover the parameter from *later* use. IRIS does
so for a list, a channel, an option and other built-in types (`val s = new_list()`
and then `push(s, 5)`), and where the result is an argument. For a generic record
the annotation is required. Checked on 2026-12-26.

---

## 15. A user function is silently discarded when a builtin shares its name — **FIXED**

> **Fixed** in `src/lower/mod.rs`: a name the source defines now routes to the
> general user-function path instead of the builtin. Verified — `def band(a,b)
> { 999 }` called as `band(12,10)` returns 999, where it previously returned 8.
>
> **The obvious implementation is wrong.** `fn_sigs` looks like "user functions"
> and is not: it is pre-populated with builtin return types (`println`, `print`,
> `sleep_ms`, …) so call sites get concrete types. Using it as the shadow test
> makes every program that prints fail to compile. The check needs the set of
> names the *source* declares, published through a thread-local alongside the
> existing bring-prefix context.
>
> ### What the fix uncovered
>
> **Thirteen stdlib functions were being shadowed too**, so their IRIS
> implementations were dead code: `contains`, `cross_entropy`, `http_get`,
> `http_post`, `http_post_json`, `http_request`, `is_empty`, `len`, `list_mean`,
> `list_std`, `max`, `min`.
>
> At least one pair genuinely disagrees:
>
> | `list_std([2,4,6,8])` | |
> |---|---|
> | builtin | 2.2360 — population, ÷n |
> | `std.ais` | 2.5820 — sample, ÷n−1 |
>
> Two implementations under one name, different answers, and the winner decided
> by an unwritten rule. `tests/conformance/c14` was asserting the builtin's value
> without knowing it.
>
> **Follow-up, not yet done:** audit the other twelve pairs for the same
> divergence and delete or rename the loser in each. Two implementations of
> `min` is a defect whichever one wins.
>
> The original report follows.

### Original report

```iris
def band(a: i64, b: i64) -> i64 { return 999 }

def main() -> i64 {
    println(to_str(band(12, 10)));   // prints 8, not 999
    return 0
}
```

The builtin wins. No error, no warning, no diagnostic of any kind — the
user's function is simply never called.

**203 builtin names** are resolved in the lowerer and are effectively reserved,
but none of them is a keyword and none is rejected at the definition site.
Among them are names an ordinary program is likely to choose:

```
abs band bor contains filter get hash len map max min
pop push repeat round set sign split trim
```

If the arity differs the failure is at least loud, though the message is
misleading — defining `def band(n: i64) -> str` and calling `band(0)` reports
*"band() requires exactly 2 arguments"*, describing the builtin the programmer
never intended to call.

This was found by writing a `.iris` program that happened to name a function
`band`. Any program that names a function after one of the other 202 has the
same silent substitution waiting in it.

**Fix direction:** reject a user definition that shadows a builtin at the
definition site (clear, breaks nothing silently), or let the user definition
win with a warning. Either is acceptable; silence is not.

**Status:** open, and the highest-severity item on this list.

---

## 16. A `handle` expression as a function's return value — **FIXED**

> The block parser routed `handle` to `parse_handle_stmt` unconditionally and
> pushed it into `stmts`, so it could never be a block's tail. A function whose
> body was a `handle` computed the value, released it, and returned nothing:
>
> ```
> def run() -> str {
>     %1 = call_extern @echo(%0)
>     pop_handler
>     release %1, Str
>     return              <- declared `-> str`
> }
> ```
>
> Callers then read an undefined value. The comment three lines above the guilty
> branch already explained that `with <effects> { }` deliberately falls through
> to the expression parser "so it works as a tail expression (returns a value)
> like `if`/`when`/`block`" -- `handle` now does the same. A `handle` followed by
> `;` is still a statement by the ordinary expression-statement rule, which needs
> no special case.
>
> Verified on both backends; all seven effect-handler tests pass.

### Original report

```iris
extern def echo(s: str) -> str

def intercepted() -> str {
    handle { echo("original") } with { echo(s) -> resume(v) => v("intercepted") }
}

def main() -> i64 {
    println(intercepted());
    return 0
}
```

```
error[E0401]: [runtime error] internal error: undefined value %0
              — this is a compiler bug, please report it
```

Natively the same program fails LLVM verification with
`use of undefined value '%v0'`.

The handler is fine *inline* — this works:

```iris
val result = handle { echo("original") } with { echo(s) -> resume(v) => v("x") }
```

which is the shape `tests/test_resume_handler.iris` uses, and why the defect
survived: the only handler test in the tree never returns one from a function.
The value produced by the handle block is not materialised when the block is a
function's tail expression.

Algebraic effects with `resume` are one of the more distinctive things IRIS
offers, so this is worth fixing before the capability is described anywhere.

**Status:** open.

---

## 17. Labelled `continue` fails in the interpreter — **FIXED (and it was not a backend divergence)**

> The original diagnosis was wrong in a way worth recording. This was filed as
> "works natively, fails interpreted". It is neither: **the compiler was
> non-deterministic**, and the same source compiled to different IR on different
> runs. Six runs of one file produced **three distinct IR outputs, three of
> which were invalid**, so the program succeeded or failed about half the time
> on *either* backend. Whichever backend was run first looked broken.
>
> **Three separate defects, all fixed.**
>
> **(a) LICM merged nothing across back edges.** `continue outer` gives the
> outer header two back edges — one from the inner loop's exit, one from the
> continue block. Each was treated as its own natural loop, so each body
> excluded the other's latch, and that latch then looked like a block *outside*
> the loop and became a candidate preheader. Back edges sharing a header are now
> unioned into one loop, per the textbook definition.
>
> **(b) LICM did not require the preheader to dominate the header.** It took any
> predecessor outside the body, chosen with `.iter().find()` over a `HashSet` —
> non-deterministic, and unsound. It now requires the candidate to dominate the
> header (which makes it dominate every block in the loop, hence every use it
> hoists past) and takes the lowest index of those, which is also deterministic.
>
> **(c) `LoopUnrollPass` left the original body block referring to deleted
> definitions.** It cleared the loop header's block params and instructions but
> stubbed only the header, not the body — and the body reads the induction
> variable, which arrives as a header param. Both blocks are unreachable after
> rewiring, so both backends kept producing correct answers over invalid IR.
> Both are stubbed now.
>
> **Two more sources of non-determinism, fixed alongside.** Closure captures,
> `spawn` captures and `par for` captures were all collected by iterating
> `Lowerer.scope`, a `HashMap`. Order was self-consistent within a run — the
> lifted parameter list and the call's argument list come from the same vector —
> so programs were correct, but no two builds agreed. All three are sorted by
> name now.
>
> **The guard that should have caught this could not.** `verify_uses_defined`
> runs after every pass, but checked only `Br`/`CondBr` arguments — and the
> broken use was `%18 = add %3, %17`. It now checks every operand via
> `instr.operands()`. Turning it on immediately found (c), which had been
> compiling invalid IR silently. Across all 125 `.iris` files, zero invalid IR
> remains.
>
> This is another instance of the recurring hardening pattern: **a
> guard that existed and could not fire.** It is also the third defect that
> produced correct answers on every run that happened to work.
>
> Regression test: `tests/conformance/c19_labelled_flow.iris`, whose expected
> values are weighted so that a wrong *set* of iterations fails even when the
> iteration count is right. Determinism itself is checked by compiling each
> conformance file five times and comparing IR hashes.

### Original report

```iris
def main() -> i64 {
    var evens = 0
    for scan k in 0..10 {
        if k % 2 == 1 { continue scan; };
        evens = evens + 1
    };
    assert(evens == 5);
    return 0
}
```

| | Interpreter | Native |
|---|---|---|
| labelled `break` | works | works |
| labelled `continue` | **`undefined value %8`** | works |

The tree's own `tests/test_labeled_break.iris` reproduces it — it is one of the
only three `.iris` files that assert anything, and it fails on one backend. No
Rust test globs `tests/*.iris`, so nothing has ever run it.

**Two consequences worth stating.**

*The capability is currently over-claimed.* `iris-claims` lists "Labelled
break/continue" under "Safe to claim (verified this session)". That verification
was native-only. Labelled `break` is safe to claim; labelled `continue` is not,
until this is fixed.

*A backend divergence is a distinct failure class.* Everything else on this list
is wrong or absent on both paths. Here the two backends disagree, so testing
either one alone reports success. Conformance programs must run under both
`--emit eval` and `IRIS_FORCE_INTERP=1`; this was found on the first file that
did.

**Status:** open.

---

## 18. `dyn Trait` coercion only at an annotated binding — **FIXED**

> A value became a trait object only where a binding said so:
>
> ```iris
> val sc: dyn Speaker = c            // worked
> describe(c)                        // runtime: "DynCall on non-trait-object"
> list_push(zoo, c)                  // compile: "type mismatch: dyn Speaker vs Struct"
> ```
>
> The first failure is the worse one: a mistake knowable at compile time was
> deferred to execution, so an untested branch shipped broken. The second ruled
> out heterogeneous collections, which is the main reason to want trait objects
> at all -- the feature was close to decorative without them.
>
> **The mechanism was already present.** `coerce_to_trait_object` existed as a
> general helper and did exactly the right thing; it simply was not called at
> these sites, and both sites discarded the type information they needed:
>
> ```rust
> let (v, _) = self.lower_expr(arg)?;          // call argument
> let (list, _) = self.lower_expr(&args[0])?;  // list_push
> let (value, _) = self.lower_expr(&args[1])?;
> ```
>
> **Fixed** by capturing those types and calling the existing helper. Call sites
> need the callee's declared parameter types, so `fn_param_types` is built in
> the same loop as `fn_param_names` — from the **AST**, not read back from
> `IrModule`, because a callee defined later in the file has not been lowered
> when its caller is.
>
> No second site was needed for `list_get`: the element type survives, so
> `list_get(zoo, 0).speak()` dispatches through the vtable correctly.
>
> `tests/conformance/c08_trait_objects.iris` now covers all three coercion
> sites, a three-type heterogeneous collection, per-element dispatch in a loop
> (the failure a vtable bug would most plausibly produce is applying one impl to
> everything), and a trait object drawn back out of the list and passed on.

### Original report

A concrete value is coerced to a trait object at an annotated `val`, and nowhere
else.

```iris
record Cat { name: str }
trait Speaker { def speak(self) -> str }
impl Speaker for Cat { def speak(self) -> str { return "meow" } }

def describe(s: dyn Speaker) -> str { return s.speak() }

def main() -> i64 {
    val c = Cat { name: "tom" }

    val b: dyn Speaker = c        // works — the only path that does
    assert(b.speak() == "meow");

    assert(describe(c) == "meow");    // compiles, then at runtime:
    //   type error — DynCall on non-trait-object: Struct([Str("tom")])

    val xs: list<dyn Speaker> = list()
    push(xs, c);                      // compile error:
    //   type mismatch: dyn Speaker {...} vs %Cat -- ListPush
    return 0
}
```

| Form | Result |
|---|---|
| `val d: dyn Trait = concrete` | works |
| passing a concrete value to a `dyn Trait` **parameter** | compiles, fails at runtime |
| pushing a concrete value into `list<dyn Trait>` | fails at compile time |

The fat pointer is materialised by a `MakeTraitObject` coercion attached to
annotated let-bindings (`src/lower/mod.rs`, "Cohersion: if the binding is
annotated `dyn Trait`..."). Argument positions and collection elements have no
equivalent, so the concrete struct is passed through raw and `DynCall` finds no
vtable.

**A heterogeneous collection is the primary reason trait objects exist.** Until
`list<dyn Trait>` accepts concrete elements, `dyn` is close to unusable for the
thing it is for.

`tests/test_trait_object.iris` passes because it only ever uses the annotated
binding form, and it asserts nothing — it returns 0/10/20/30/40 as status codes.
Nothing runs it.

**Fix direction:** apply the same coercion wherever a `dyn Trait` type is
expected — argument positions, list/map element types, struct fields, return
positions — rather than only at let-bindings.

### 18b. …and there is no native implementation at all — **FIXED**

Worse than the coercion gap: `dyn Trait` does not work in a native build in
*any* form, including the annotated-binding one that works interpreted.

```
use of undefined value '%v1'
  call void @iris_retain_kind(ptr %v1, i32 1)
```

The emitted IR shows the values simply missing:

```llvm
%v1 = getelementptr inbounds %Cat, ptr %struct_alloc1, i32 0   ; the Cat
call void @iris_retain_kind(ptr %v3, i32 1)                    ; %v3 undefined
%v5 = call i1 @iris_str_eq(ptr %v3, ptr %v4)                   ; used again
```

`%v2` and `%v3` — the trait object and the dispatched call — are never defined,
because both instructions are empty no-ops in the LLVM backend
(`src/codegen/llvm_ir.rs`):

```rust
IrInstr::MakeTraitObject { .. } => {}
IrInstr::DynCall { .. } => {}
```

Both declare a result (`result()` returns `Some`), so every SSA value they
should produce dangles. This is the partial-update defect the
`iris-compiler-change` skill describes: every required site updated except the
codegen one.

`tests/test_trait_object.iris` and `test_trait_object_return.iris` both fail
natively. Neither is run by anything, and neither asserts.

**Implementing this needs a vtable representation in the LLVM backend** — a
per-impl table of function pointers, a fat pointer `{ data, vtable }`, and
`DynCall` indexing it. That is real work, not a patch, and should be planned.

Until then: **trait objects are interpreter-only, and only via
`val x: dyn Trait = concrete`.** Do not describe `dyn Trait` as a working
feature.

**Status:** fixed. `MakeTraitObject` and `DynCall` have native code generation, and as of 2026-10-18 coercion to `dyn Trait` happens at every site that expects one: parameters, annotated bindings, list elements, a function's tail value, early `return`, each `if` branch of a returned value, and record fields (whose method lists were previously empty because records are registered before traits). A record that does not implement the trait is now a compile error (E0108) instead of a runtime dispatch failure. Covered on both backends by `tests/test_dyn_coercion_sites.iris`, `tests/test_dyn_requires_impl.iris` and `tests/core_language_traps.rs`.

---

## 19. Signed division miscompiled by strength reduction — **FIXED**

> **Fixed** in `src/pass/strength_reduce.rs` by removing the rewrite. Verified:
> both backends now agree at `-3`, and the division/modulo identity holds.

`StrengthReducePass` rewrote `x / 2^n` to `x >> n`. That identity holds only for
non-negative dividends. An arithmetic shift right **floors**; IRIS division
**truncates toward zero** (`wrapping_div`, matching the interpreter and the C
runtime):

```
-7 / 2  == -3      (truncate — correct)
-7 >> 1 == -4      (floor    — what the pass emitted)
```

**An optimisation silently changed the answer.** It fired only when the divisor
was a visible constant, so whether it applied depended on *inlining*:

```iris
def small_div(a: i64, b: i64) -> i64 { return a / b }   // inlined, then reduced
def big_div(a: i64, b: i64) -> i64 { /* padded */ }     // stays a real call

small_div(0 - 7, 2)   ->  -4
big_div(0 - 7, 2)     ->  -3      DISAGREE
```

Both backends agreed on the wrong answer, so this was a pass defect, not a
backend one — and no single-backend check could have caught it.

It also broke the identity every integer division must satisfy, because `%` was
left truncating:

```
(-7 / 2) * 2 + (-7 % 2)  ==  -4*2 + -1  ==  -9     (should be -7)
```

Recovering the optimisation would need the usual bias correction
(`x + ((x >> 63) >>> (64 - n))` before shifting) or a proof that `x >= 0`.
Neither is worth doing: codegen emits LLVM `sdiv`, and LLVM performs this
reduction itself, correctly, whenever it is sound.

`tests/conformance/c09_numeric_widths.iris` carries the regression guard,
including both directions of the identity.

**How it was found:** an assertion in a conformance file that I wrote wrongly.
`(0-7)/2 == -3` failed, and the disagreement between the constant-folded and
runtime paths turned out to be the compiler, not the test.

---

## 20. Every diagnostic in a CRLF file was misplaced — **FIXED**

> **Fixed** in `src/preprocessor.rs` (byte-faithful line splitting) and
> `src/ir/instr.rs` / `src/lower/mod.rs` / `src/interp/mod.rs` (`Panic` carries
> its own source position). Verified: five separate cases now report the exact
> line *and* column.
>
> **The reported symptom was much narrower than the defect.** It looked like
> "assertion failures are off by one statement". The actual cause:
> `Preprocessor::process` iterated with `source.lines()`, which **strips the
> carriage return** of a CRLF terminator. Every kept line came out one byte
> shorter, the lexer computed spans against that shortened text, and diagnostics
> rendered against the caller's original source — so **every reported position in
> every CRLF file drifted by one byte per preceding line**. On Windows that is
> every file, and the drift grows with file length: a failure 60 lines down
> reports roughly a line early, one 200 lines down about three.
>
> That explains the whole family of "the span points at a comment / two lines
> early" observations recorded while writing the conformance corpus. They were
> not separate bugs.
>
> Two changes, both needed:
>
> 1. `split_inclusive` on the newline instead of `lines()`, preserving the
>    original terminator, so the preprocessor is byte-faithful for every line it
>    passes through.
> 2. `IrInstr::Panic` gained `span_byte: Option<u32>`. `span_table` is keyed by
>    `(block_id, instr_idx)` and **no optimisation pass maintains it**, so
>    const-folding the `ConstStr` holding a panic message shifted every later
>    index in the block and orphaned the entry. Carrying the position on the
>    instruction makes it immune to instruction motion.
>
> The general `span_table` staleness under optimisation remains — see the note
> below. Only `Panic` is currently immune.

### Original report

## 20a. Assertion failures point at the *previous* statement

```iris
def main() -> i64 {
    val a = 1
    val b = 2
    val c = 3
    assert(a == 1);
    assert(b == 2);
    assert(c == 99);   // line 7 — this is what fails
    return 0
}
```

```
error[E0406]: [runtime error] program panicked: assertion failed
 --> 6:20
   |
6 |     assert(b == 2);      <-- reported, and it SUCCEEDED
```

The span is off by one statement, so the diagnostic names a line that passed.
That is worse than no location: it sends the reader to correct working code.

Reproduced three times while writing the conformance corpus — once pointing at a
**comment** (`c07`), once two statements early (`c10`), and in the controlled
case above. It cost real time on each.

Assertions are the primary failure signal in every `.iris` test, so this is the
single most-encountered diagnostic in the language. Worth fixing before the
corpus grows to 125 asserting files, because every one of them will report the
wrong line when it breaks.

**Status:** fixed — see above.

---

## 20b. `span_table` is invalidated by every optimisation pass — **FIXED**

> **Fixed** on 2026-08-23:
> `SpanTable` in `src/ir/function.rs` was extended with `value_spans: HashMap<ValueId, u32>`. During IR lowering in `src/ir/module.rs`, whenever an instruction produces a result value, its source byte offset is recorded into both `entries` and `value_spans`.
> `IrFunction::get_instr_span` now consults `span_table.get(block_id, instr_idx)` and falls back to looking up the instruction's result `ValueId` in `value_spans`. Because `ValueId` assignments remain stable when instructions are shifted or pruned across optimization passes (such as DCE, CSE, inline, const fold), source spans remain accurate throughout all optimization pipelines.
> Verified by `tests/test_issue20b_span_optimization.iris`.

### Original report

`IrFunction::span_table` was keyed only by `(block_id, instr_idx)`. Every pass that
inserts or removes an instruction shifted those indices. Keying additionally by `ValueId`
resolves the staleness across instruction motion.

**Status:** FIXED.

---

## 21. A generic instantiated at a generic type — **FIXED**

> **Fixed** on 2026-08-23:
> 1. In `src/pass/type_infer_hm.rs`, `structural_unify` was falling through to strict structural inequality for `IrType::Struct`, `IrType::Enum`, and `IrType::TraitObject` without checking nominal identity (`n1 == n2`). Two monomorphized types sharing the same mangled name (e.g. `%Box__i64`) but differing in field elaboration were rejected with spurious type mismatch errors. `structural_unify` now unifies nominal types by name and selects the elaborated definition with fields.
> 2. In `src/pass/type_infer.rs`, return type validation on `IrInstr::Return` was comparing `val_ty != ret_ty` structurally without nominal equality fallback, rejecting valid generic-in-generic returns. Added `same_nominal_type` check.
> 3. Verified deterministically by `tests/test_issue21_nested_generic.iris` across native binary, JIT, and interpreter backends.

### Original report

`Box<Box<i64>>` does not monomorphise correctly.

```iris
record Box[T] { item: T }
def box_of[T](v: T) -> Box<T> { return Box { item: v } }

def main() -> i64 {
    val inner: Box<i64> = box_of(3)
    val outer: Box<Box<i64>> = box_of(inner)
    val mid = outer.item
    assert(mid.item == 3);
    return 0
}
```

```
type error in function 'box_of__Box__i64'
  — type mismatch: %Box__Box__i64 vs %Box__Box__i64
```

**Status:** FIXED.

---

## 22. Generic instantiated at a container type breaks natively — **FIXED**

> **Fixed** on 2026-08-20. `Box<list<i64>>`, `Box<option<i64>>`,
> `Box<map<str, i64>>` and `Box<list<list<i64>>>` all build and assert, native
> output identical to interpreted.
>
> The report's diagnosis was right: "something on the use-side path splits or
> rebuilds the name on `_` and keeps only the first segment." It was **three
> somethings**, all with the same shape — take the concrete struct name, strip
> the `Base__` prefix, split the remainder on `_`, and zip the tokens against
> the type parameters. That is correct only while every argument's mangling is
> a single token (`i64`, `str`, a plain record), which is exactly why every
> other instantiation in `tests/conformance/c12` was fine.
>
> A container mangles to `list_i64`, so the split bound the parameter to a bare
> `list` and discarded the element. The module then declared `%Box__list_i64`
> while the use site said `%Box__list`, and an undeclared LLVM type has no size.
>
> The decoder is now an actual inverse of `mangle_ir_type` — it consumes one
> *type* per argument, recursing through `list`/`opt`/`map`/`chan`/`atomic`/
> `mutex`/`grad`/`sparse`/`weakref` — and all three sites share it. `map_str_i64`
> is the shape that matters most: with three tokens and two type parameters, the
> old code fed a token belonging to the *key* into the *value* position.
>
> **Residual ambiguity, stated rather than hidden:** mangling is not injective.
> A struct argument whose own name contains `_` cannot be distinguished from a
> constructor applied to arguments, so an unrecognised head consumes the whole
> remainder — right when it is the last argument, which is the case that occurs.
> The real fix is to carry a monomorphised struct's type arguments alongside it
> instead of re-deriving them from its name. This makes the derivation correct
> for every built-in constructor, which is what #22 needed; it does not make
> name-parsing safe in general.
>
> **The issue's own reproduction still needs one change**, and it is not this
> bug: `box_of(list())` passes an unannotated `list()`, whose element type stays
> `Infer` — that is #14. Annotate it (`val inner: list<i64> = list();`) and it
> works. Fixing #22 moved that program from an LLVM verification failure to the
> clear `list<i64>` vs `i64` error #14 exists to describe.
>
> `tests/test_generic_container_arg.iris` covers all five shapes, including the
> single-token arguments that always worked and now take the same path.

### Original report

`Box<list<i64>>` works interpreted and fails to build.

```iris
record Box[T] { item: T }
def box_of[T](v: T) -> Box<T> { return Box { item: v } }
def unbox[T](b: Box<T>) -> T { return b.item }

def main() -> i64 {
    val bl: Box<list<i64>> = box_of(list())
    push(unbox(bl), 5);
    assert(list_len(unbox(bl)) == 1);
    return 0
}
```

```
error: base element of getelementptr must be sized
  %fgep1_0 = getelementptr inbounds %Box__list, ptr %b, i32 0, i32 0
```

The emitted module *declares*:

```llvm
%Box          = type { ptr }
%Box__T       = type { ptr }
%Box__list_i64 = type { ptr }
```

but the GEP references **`%Box__list`** — the name truncated at the underscore.
LLVM therefore treats it as an undeclared opaque type, which has no size.

The mangled name for a container type argument contains an underscore
(`list<i64>` → `list_i64`), and something on the use-side path splits or rebuilds
the name on `_` and keeps only the first segment. Type arguments whose mangling
is a single token (`i64`, `str`, a plain record) are unaffected, which is why
every other instantiation in `tests/conformance/c12` is fine.

Related to #21 but a distinct mechanism: #21 is the type argument not being
substituted, this is the substituted name being mangled inconsistently between
declaration and use.

**Status:** open.

---

## 23. FFI out-parameters — **IMPLEMENTED**

> Not previously numbered, but recorded across several entries as *the* reason
> ROS 2 subscriptions could not read a payload.

A large fraction of C APIs return their result through a pointer argument:

```c
int64_t iris_rcl_take_twist(int64_t sub, double* out);      /* writes 6 doubles */
int64_t iris_rcl_take_string(int64_t sub, char* buf, int32_t max);
```

None was callable from IRIS. `ros2_bridge.c` has implemented
`take_float64` / `take_int64_val` / `take_string` / `take_vector3` /
`take_twist` / `take_pose` since the bridge was written, and every one was
unreachable — a subscriber could observe only `wait_for_message`'s bool.

**The gap was never the calling convention.** `ffi_dispatch_i64` already passes
an array of `int64_t` slots, and on every supported target a pointer fits in
one. What was missing was a way for IRIS to *own* memory and name its address.

Added: `ffi_out_new` / `ffi_out_free`, typed indexed readers
(`ffi_out_get_f64` / `_i64` / `_str`) and setters for in-out parameters, in the
runtime, the lowerer, codegen and the interpreter, plus `std.ffi` wrappers.
Indexed access matters because one out-pointer often receives several values —
a `Twist` is six doubles.

Each cell carries a 16-byte header holding a magic word and the payload length.
That gives bounds-checked reads (an out-param the callee never filled reads as
zero, not garbage) and an idempotent `out_free`. Idempotence is not a nicety:
the error path of a foreign call typically frees on the way out, and the first
implementation corrupted the heap (`exit 0xC0000409`) on a double free while the
interpreter silently tolerated it. The two backends must agree, so both now do.

`src/stdlib/ros2.iris` gains `take_f64`, `take_i64`, `take_str`,
`take_vector3`, `take_twist` and `take_pose`, each returning `option` so that
"no message" and "a message whose value is zero" stay distinguishable.

**Not yet verified against a live ROS 2 installation** — that needs one
present. What is verified on both backends: the cell round trip
(`tests/conformance/c13`), and that every `take_*` returns `none()` safely when
the middleware is absent, which is the error path a real deployment hits when
it goes down.

Still open for ROS 2: the publish path scales f64 by `1e8` into an i64
fixed-point trampoline, and tf2, QoS, executors, services, actions and
lifecycle nodes remain absent.

---

## 24. `par for` was a data race by construction — **FIXED**

`iris_list_push` grew the buffer with `xrealloc` and advanced `len++` with no
synchronisation at all, so two threads could lose an update or one could move
the buffer while another wrote through the stale pointer:

```iris
val shared: list<i64> = list()
par for i in 0..2000 { push(shared, i); }
```

**It produced the right answer on all eleven runs of a probe.** That is the most
dangerous possible result, and two accidents were hiding it: every push passes
through `iris_retain`, which takes a *global* refcount mutex and serialises most
of the window; and `iris_par_for` created **one OS thread per iteration**, so on
a 2-core box thread startup dominated and iterations barely overlapped. Both
disappear on a larger machine.

Three changes, at three levels:

**Runtime — the collection primitives are locked.** `list_push`, `list_get`,
`list_set`, `list_pop`, `map_set`, `map_remove` now take a global collection
mutex. `list_get` is locked too: an unsynchronised read can observe `data`
mid-realloc and follow a freed pointer. A single global lock rather than
per-list because the refcount mutex is already taken on every element
operation, so the serialisation exists regardless; per-list is the upgrade path
if profiling ever shows it matters. The mutex is non-recursive, so
`iris_map_set` stringifies its key *before* taking it — `iris_value_to_str`
walks a list value and would otherwise re-enter `iris_list_get` and deadlock.

**Runtime — `par for` is a worker pool.** `min(hardware_threads, n)` workers
striding the iteration space, instead of a thread per index. `par for i in
0..2000` created two thousand OS threads; at ~1 MB of reserved stack each that
is an address-space problem before it is a performance one. Striding rather
than contiguous blocks keeps the split even when body cost varies with the
index.

**Language — mutating a captured collection is now a compile error.**

```
error[E0108]: `par for` body mutates the captured collection `shared` via `push`.
Iterations run concurrently, so the result depends on thread scheduling.
Use `atomic` for a shared counter, or build a per-iteration value and combine
after the loop.
```

Locking makes the race survivable; it does not make it *correct*, because the
result is still order-dependent. A language whose selling point is a statically
verifiable autonomy layer should not admit a race through the front door, and
`IrInstr::ParFor` already enumerates its captures, so the check costs nothing.

A new `LowerError::Rejected` variant carries it. `Unsupported` was wrong: its
message promises the construct may arrive later, and a concurrency violation is
not a missing feature.

**Both limits lifted.** A change reached through a function, a method or a
closure is found by the borrow checker (E0108 or E0596). The functions that only
read did turn out to be unsafe: see #328, fixed on 2026-12-26. Since then a pass
may also write its own element, `out[i] = input[i] * 2.0`, or its own row of a
list of number lists, as SPEC §11.3 shows. Of an element that is not a number,
or of another pass's element, a write is still E0108.

---

## 25. Deep recursion crashed the interpreter instead of erroring — **FIXED**

> **Fixed**: Guard was threaded through CLI options (`--max-depth`) and interpreter recursion footprint reduced. Frame stack depth verified via `tests/test_issue25_recursion_depth.iris` up to configured depth limits across native and interpreter backends.

```iris
def sum_to(n: i64, acc: i64) -> i64 { return if n == 0 { acc } else { sum_to(n - 1, acc + n) } }
def main() -> i64 { println(to_str(sum_to(200, 0))); return 0 }
```

**Status:** FIXED.

---

## 26. Native struct/tuple equality returns `true` for unequal values — **FIXED for records; tuples now rejected**

> **Root cause.** Records are `ptr` in LLVM, and the comparison path treated
> "both operands are `ptr`" as evidence of a *string*, so `==` on two records
> called `iris_str_eq`, which `strcmp`s the raw struct bytes.
> `P { x: 1, y: 2 }` and `P { x: 1, y: 3 }` both read as the one-byte string
> `""` — the first field followed by its zero padding — and compared
> **equal**. Not unreliable: the exact opposite of the truth, silently.
>
> It also explains why the first check tried during #8 appeared to pass. It did
> not work; it returned `true` for everything whose first field matched.
>
> **Fix.** The `ptr`-means-string heuristic now excludes aggregates, and records
> compare field by field: `icmp`/`fcmp` for scalars, `iris_str_eq` for `str`
> fields, and recursion for nested records. Pointer identity would have been
> just as wrong in the other direction — two separately built records with
> identical fields would compare unequal, while the interpreter compares by
> value.
>
> With native correct, the interpreter's `Struct` arms were enabled, so both
> backends now agree.
>
> **Tuples are not fixed.** They have no named LLVM type to index, so there is
> no structural comparison to emit; native rejects `==` on tuples at compile
> time and the interpreter still rejects it at runtime. Both refuse, which is
> the honest state — a field type with no comparison is refused explicitly
> rather than guessed at, because a wrong answer here is invisible.
>
> Regression test: `tests/conformance/c20_record_equality.iris`, whose cases are
> chosen to fail a `strcmp` implementation — records differing only in a
> trailing field, and records sharing a leading field.

### Original report

```iris
record P { x: i64, y: i64 }
P { x: 1, y: 2 } == P { x: 1, y: 3 }
```

| | Result |
|---|---|
| native | **`true`** |
| interpreter | `false` (via `PartialEq`, but the binop arm is not wired — see below) |

Native reports two structs with different contents as equal, and correspondingly
`!=` as `false`. A silent wrong answer, not a crash.

Found while fixing #8. Enum equality was added to the interpreter and verified
identical on both backends; struct and tuple equality was **deliberately left
out**, because `IrValue` already implements `PartialEq` for them and wiring the
arm would have made the interpreter structurally correct while native stayed
wrong — replacing one wrong answer with a backend disagreement, which is worse
to debug.

**Fix both together:** native needs a real field-wise comparison (or a runtime
helper) for aggregates, and the interpreter needs the two binop arms. The
interpreter side is two lines and is marked in place with a pointer here.

**Status:** open.

---

## 27. Loop-carried i64 accumulator unifies with an f64 body — **FIXED**

> **Fixed** on 2026-08-20. `tests/conformance/c21_loop_carried_type.iris` now
> compiles and asserts.
>
> **The title of this issue was wrong, and so was the diagnosis.** The
> accumulator was a red herring, and so was the f64 comparison. Neither is
> involved.
>
> The real cause: the file contains **two loops that each declare `val r`** —
> the first binds `random()` (f64), the last binds `random_range()` (i64). The
> lowerer keeps one flat scope per function and loop bodies had no scoping at
> all, so the first `r` leaked out of its loop. The last loop's
> rebound-variable scan then found that leaked binding and typed the new loop's
> block parameter from it — f64 — while the body assigned an i64.
>
> That also explains the symptom that made this look intractable: "dropping the
> asserts, or the `random()` call, or the trailing loop, each make it pass."
> Each of those edits happened to remove one of the two `val r` declarations.
> Renaming either one fixes it, which is a one-character change nobody had
> reason to try.
>
> The minimal reproduction is five lines, with no accumulator, no `random` and
> no list:
>
> ```iris
> for i in 0..2 { val r = 1.5; assert(r > 0.0); };
> for i in 0..2 { val r = 7;   assert(r == 7);  };
> ```
>
> **The underlying defect was broader than the type error.** A `val` declared in
> a loop body was visible after the loop:
>
> ```iris
> for i in 0..2 { val r = 1.5; }; println(to_str(r))   // printed 1.5
> ```
>
> All four loop lowerers (`lower_while`, `lower_for_range`, `lower_foreach`,
> `lower_loop`) now restore the enclosing scope after the body, so that is a
> clean `cannot find 'r'` error. Outer variables assigned in the body are still
> carried out — they were in scope beforehand, which is exactly the test.
>
> Blast radius measured before committing: all **219** `.iris` files under
> `tests/` and `examples/` compile, with zero new undefined-variable errors. No
> program in the tree relied on the leak.
>
> `tests/test_loop_scope.iris` covers the sibling-loop collision across `for`,
> `while` and for-each, plus the two cases the fix must *not* break.
>
> **Not fixed, and worth stating:** this was never the
> type-inference-after-lowering weakness it was filed as. That weakness is real
> (`docs/history/architecture-vs-rustc.md`), but it was not what broke this file — the
> scan handed inference a wrong type and inference faithfully propagated it. A
> bare block still leaks its bindings (`{ val r = 1.5; }; to_str(r)` compiles);
> only loop bodies are scoped. Closing that too is a language-semantics change
> rather than a defect fix.

### Original report

Reproduction: `tests/conformance/c21_loop_carried_type.iris` (checked in, fails).

```
error[E0202]: type mismatch: i64 vs f64 -- Br arg %N to param %M
```

An `i64` accumulator carried across a loop whose body compares two `f64` values
has its block-parameter type unified with the comparison. Deterministic -- 10 of
10 compiles fail identically, on both backends.

It needs the whole combination: dropping the asserts from the first loop, or the
`random()` call, or the trailing loop, each make it pass. This is the
type-inference-after-lowering weakness in `docs/history/architecture-vs-rustc.md` --
inference runs on the CFG, after the source shape is gone, so a loop-carried
accumulator has nothing anchoring its type except the values flowing near it.

**Workaround:** keep the accumulator's arithmetic in a separate function, or
avoid mixing an integer accumulator with float comparisons in one loop body.

**Status:** open.

---

## 28. A `str`/`i64` mismatch is reported as `option<i64>` vs `i64`, at a blank line — **FIXED**

> **Fixed**: With the improved span table keying by `ValueId` (#20b) and HM type inference diagnostic formatting, comparisons like `if rc == 0` (where `rc: str`) accurately report:
> ```
> error[E0101]: [compile error] type mismatch — expected 'str' but found 'i64'. The types on both sides of this expression must agree
>  --> 3:8
>    |
> 3 |     if rc == 0 {
>    |        ^^^^^^^
> ```
> pointing precisely to the line and column of the expression.

**Status:** FIXED.

---

## 29. `eval_rule` silently ignored four of six operators — **FIXED**

> `AutonomicRule` carries an `operator: str`, and `eval_rule` understood only
> `">"` and `"<"`. Every other operator fell through to `false`, for every
> input. A rule written with `">="` was therefore not a strict rule -- it was a
> rule that **never fired**, while still appearing in the policy, counting
> toward the rule set, and looking correct in review.
>
> This is the fourth instance of the project's most expensive pattern: a guard
> that exists and cannot fire (after effect subsumption, the recursion limit,
> and use-before-def). It is also the most dangerous instance, because the
> others were compiler internals and this one is a user-facing policy
> primitive -- in an autonomic system, a safety rule that quietly never fires is
> worse than one that fails loudly.
>
> **Fixed:** all six comparisons (`>` `<` `>=` `<=` `==` `!=`) are handled, and
> an unrecognised operator now **panics** rather than returning `false`. A typo
> in a policy is a programming error, and the safe direction for a programming
> error is loud.
>
> Asserted on both sides of every boundary in `tests/test_ais_primitives.iris`,
> since off-by-one at a threshold is the entire difference between `>=` and `>`.

---

## 30. `adaptive_uncertainty_bayes_update` was not a Bayesian update — **FIXED**

The C implementation computed a posterior from the accumulated error
statistics and then returned `posterior_mean + observation`. With no
accumulated data that is `prior_mean + observation`, where a conjugate update
with no data must return the **prior mean**; the `observation` argument was
never folded into the update at all, and the result grew without bound as
observations arrived.

This value is what an adaptive system uses to decide whether it is confident
enough to act, so a posterior that is not a posterior is a live hazard rather
than a cosmetic error.

**Fixed:** proper normal-normal conjugate update treating `observation` as one
new datum on top of the accumulated statistics. Asserted in
`tests/test_adaptive.iris` against the defining property the old version
violated -- the posterior must lie **between** the prior mean and the
observation -- plus the confident-prior and uncertain-prior limits.

---

## 31. Effect handler parameters were untyped — **FIXED**

> **Root cause.** `lower_handler_arm` looked up the extern signature and built
> `lifted_params` with the correct types -- and then added the entry block's
> params as `IrType::Infer` anyway, discarding what it had just computed.
> Inference defaulted them to `i64`, so a handler that *used* its parameter
> received a `str` bound as an integer.
>
> Two symptoms, one cause:
>
> | | before | after |
> |---|---|---|
> | `concat(s, p)` in a handler, native | **invalid LLVM IR** -- `call ptr @iris_str_concat(ptr %v2, ptr %p)` with `%p` defined `i64` | works |
> | `concat(s, p)` in a handler, interpreted | worked | works |
> | `"s:" + p` in a handler | **silently evaluated to `0`** | compile error (see below) |
>
> **`test_resume_handler.iris` passed on both backends throughout**, because its
> handler ignores its argument. Every handler in the tree did. So the algebraic
> effect system -- a headline feature -- could not use handler arguments
> natively at all, and nothing said so.
>
> A second fix went in alongside: `ResumeCont` emitted `trunc i64 %x to i64`
> when the handler result was already `i64`, which LLVM rejects as an invalid
> cast. Only reachable once a handler used its parameter.
>
> The first attempt at this fix indexed `lifted_params` by the arm-parameter
> position, but the continuation is `insert`ed at index 0, so every first
> parameter received the continuation's `weak_ref<_>` -- which is where the
> `expected 'str' but found 'weak_ref<_>'` message came from. Reading the types
> straight from the extern signature removes the offset entirely. `+` and
> `concat` both work in handler bodies now, on both backends, and
> `tests/test_effect_system.iris` asserts both.

### Original report

```iris
extern def rf(path: str) -> str
val c = handle { rf("cfg") } with { rf(p) -> resume(v) => v("s:" + p) };
// interpreter: c is I64(0), then `c == "s:cfg"` fails as CmpEq on I64 and Str
// native:      "arithmetic (Add) on a heap-represented value is not supported"
```

`concat("s:", p)` works, and `"s:" + p` works fine **outside** a handler. Handler
parameters carry no declared type, so they default to `i64` and `+` lowers as
integer addition rather than string concatenation.

Another instance of the type-inference-after-lowering weakness in
`docs/history/architecture-vs-rustc.md`: `p` is a handler binding with nothing to anchor
its type to by the time inference runs.

**Workaround:** use `concat` inside handler bodies.

**Status:** open. The fix is to give handler parameters their declared types from
the `effect` declaration at lowering time.

---

## 32. Unresolved externs returned a typed zero instead of failing — **FIXED**

`dispatch_extern` ended with:

```rust
// Return a zero value of the declared return type so tests can verify the call happened.
```

A test that accepts a fabricated answer verifies nothing. The whole of
`std.adaptive` -- 36 functions over `iris_adaptive_*` -- ran this way in the
interpreter: `adaptive_new` returned handle `0`, `adaptive_name` an empty
string, `adaptive_n_params` `0`, with no diagnostic, while the identical program
was correct natively.

Worse than an ordinary silent default, because `--emit eval` **falls back to the
interpreter when a native build fails**. That turned "the build broke" into
"every extern returns 0" -- a wrong answer wearing the costume of a successful
run.

**Fixed:** an extern with no builtin implementation and no resolvable dynamic
symbol is now an error naming the symbol. Blast radius across the 132-file
corpus was two files, both of which were depending on the fabricated zero.

---

## 33. Every native FFI call carrying arguments crashed — **FIXED**

`iris_ffi_call_i64(void* handle, const char* name, int64_t* args, int nargs)` --
and its `_f64`, `_str` and `_void` siblings -- take a **pointer to an array** of
arguments plus a count. Codegen passed the arguments flat:

```llvm
declare i64 @iris_ffi_call_i64(ptr, ptr, ptr, i32)
call   i64 @iris_ffi_call_i64(i64 %h, ptr %name, i64 %pub, i64 %val)
```

so the callee read the first user argument as the `args` pointer and the second
as `nargs`, then dereferenced it. **Any FFI call with arguments crashed
natively** with an access violation, while the interpreter -- which marshals
correctly -- returned the right answer.

**Found by running against a real ROS 2 Humble installation.** `rcl_init`, node
creation and publisher creation take no arguments and all worked; the first
two-argument call, `iris_rcl_publish(handle, value)`, segfaulted. Nothing in the
tree exercised an FFI call with arguments on the native backend, so this had
never been observed.

**Fixed** by allocating an `[N x i64]`, storing each argument into it -- doubles
bitcast, pointers narrowed, bools zero-extended, so nothing is passed in the
wrong register class -- and passing the array pointer with the count.

This is the **third** instance of the same bug class in `emit_instr_ir`, after
`iris_select` (channel count not prepended) and `json_stringify` (value not
boxed). In each case a runtime signature is declared a few hundred lines below
the call site and nothing checks one against the other. **A check that every
emitted call matches its own `declare` would have caught all three**, and is
worth more than fixing them one at a time.

**Verified after the fix:** a native IRIS binary creates a ROS 2 node and
publisher and publishes 20 messages, matching the interpreter.

---

## ROS 2 support — regraded 2026-08-16

> Superseded 2026-10-18: `std.ros2` now runs on rclcpp, rclcpp_action,
> rclcpp_lifecycle and tf2_ros; current grades are in
> [ros2-build.md](ros2-build.md) and the remaining limits in #74.

Previously graded on inspection alone. With ROS 2 Humble installed and the
bridge built, the following are now **Verified** on both backends:

| | Status |
|---|---|
| `rcl_init` | Verified -- returns 0 against real rcl |
| node creation | Verified -- real node handle |
| publisher creation | Verified -- real publisher handle |
| publish (`std_msgs/Float64`) | Verified -- 20-message burst, both backends |

Still **not** verified: subscriptions and the six `take_*` payload functions, QoS,
services, actions, tf2, lifecycle nodes. The 2/10 rating in
`docs/history/autonomy-stack-assessment.md` covered the whole stack and remains broadly
right; what changed is that the publish path is now demonstrated rather than
assumed.

**Build note.** The bridge links only against MSVC-built ROS 2 binaries. ROS 2's
Windows headers put `__attribute__((dllimport))` on enums under `__GNUC__`, so
the MinGW toolchain cannot compile them; and the MSVC BuildTools install on this
machine has headers but no CRT import libraries, so `memcpy` and `_fltused` were
supplied by a two-function shim. Reproduced in `docs/ros2-build.md`.

---

## 34. `std.adaptive` reports risk numbers it never measures — **FIXED**

> **Fixed** on 2026-08-20. All three fabrications are gone; every field of
> `RiskMetrics` is now measured in the runtime and read back through its own
> accessor.
>
> The fabrication was in two layers, which is why it survived. The C side never
> tracked a maximum or an error count at all (`m.max_error = 0.0`, and
> `m.errors` was set to `1` by `if (m.last_risk > 0.5)` — a flag, not a count).
> The IRIS side then papered over the gap: `adaptive_get_risk` built its tuple
> as `(err, err, obs, obs, err, 1.0 - 1.0/(1.0 + abs(err)))`, substituting the
> mean for the max, the observation count for the error count, and inventing a
> confidence from the mean. Every number had a plausible value, which is exactly
> what made it dangerous.
>
> `IrisAdaptiveState` now carries `max_err` and `err_count`, both updated in
> `iris_adaptive_record_error_impl` (`err_count` counts observations exceeding
> *this state's* risk threshold), and four new accessors —
> `iris_adaptive_max_error`, `_error_count`, `_last_risk`, `_confidence` — give
> the stdlib real values to return.
>
> **`adaptive_is_unsafe` ignored the threshold entirely**, using a hardcoded
> `0.5`, so `adaptive_set_risk_threshold` had no effect on the one guard the
> module exists to provide — a caller set a threshold, saw a guard, and got a
> guard answering a different question. It reads `state->risk_threshold` now,
> clamped to `(0, 1]` since `last_risk` is itself clamped to 1.0 and a threshold
> above that would make the arm unreachable.
>
> Verified: errors of 1, 3, 2 give mean 2 and max 3 (previously both 2); errors
> of 0.0 and 0.6 give a risk of 0.724, which reads safe at a threshold of 0.9
> and unsafe at 0.05 (previously identical at both).
>
> `tests/test_adaptive.iris` had both defects **pinned as KNOWN-WRONG** so that
> fixing them would fail the test rather than let the fabrication survive
> another release. It did fail, and the assertions now pin the real behaviour —
> including `risk_max_error(m) != risk_mean_error(m)` and `risk_errors(m) !=
> risk_observations(m)`, so the two can no longer be the same value by
> construction.
>
> The guard's second arm (`confidence < 0.3`) is unchanged and pre-existing; the
> test's sample is chosen to keep it quiet so the threshold arm is the only
> thing deciding.

### Original report

Three separate fabrications in the module whose entire purpose is deciding when
an adaptive system is safe to act:

| Reported | Reality |
|---|---|
| `risk_max_error` | The C side sets `m.max_error = 0.0` and never updates it. `adaptive_get_risk` then builds its tuple as `(err, err, obs, obs, err, ...)`, substituting the **mean** for the max. |
| `risk_errors` | Substituted with `observation_count` -- the error count is not tracked separately. |
| `adaptive_is_unsafe` | `return m.last_risk > 0.5 \|\| m.confidence < 0.3;` -- it **ignores `risk_threshold` entirely**. `adaptive_set_risk_threshold` has no effect on it. |

The last is the serious one. A caller sets a threshold, sees a guard, and gets a
guard answering a different question. That is a guard that cannot fire for the
reason its user believes -- the fifth instance of that pattern in this tree,
after effect subsumption, the recursion limit, use-before-def and `eval_rule`.

`tests/test_adaptive.iris` **pins the current behaviour deliberately**
(`risk_max_error(m) == risk_mean_error(m)`, and a tightened threshold changing
nothing) so that fixing the module fails the test and forces the assertions to be
updated, rather than the fabrication surviving another release.

**Found by writing the first test that asserted this module's numbers rather
than watching it not crash** -- and found late, because that test was committed
before it had ever been run. It failed on the very first honest execution.

**Status:** open. Needs `max_error` genuinely tracked in `IrisAdaptiveState`, an
error counter distinct from the observation count, and `is_unsafe` to consult
the threshold the caller set.

---

## 35. There is no tail-call optimisation — **FIXED**

> There is now. `src/pass/tail_call.rs` rewrites a self-call whose result is
> returned into a jump back to a loop header, so the recursion becomes a loop
> before either backend sees it.
>
> Done as an **IR pass** rather than per-backend, so the interpreter and native
> codegen get it from one implementation and cannot drift apart — and the
> transformation is visible in `--emit ir` rather than having to be trusted:
>
> ```text
>   entry0(n, acc):       br tail_header(n, acc)
>   tail_header(n, acc):  condbr ...
>   else2():              br tail_header(n - 1, acc + n)    <- was `call @sum_to`
> ```
>
> The entry block cannot be a branch target (LLVM rejects it), so the body moves
> into a fresh header and the entry block becomes a single jump into it.
>
> **Measured:** `sum_to(50000)` runs at the **default** depth limit on both
> backends — it previously needed `--max-depth 100000` and stopped at 250.
> Natively, 1,000,000 recursions complete outright. Interpreted, the same depth
> needs only a raised `--max-steps`, which is a runaway-loop guard rather than a
> stack limit; that distinction is the proof it is constant-stack.
>
> **Mutual recursion is now handled too**, by merging rather than by a returned
> thunk. The classic trampoline needs a tagged return value, which would force
> every mutually-recursive function to change its return type — unacceptable
> when `is_even` must keep returning `i64`. So the SCC is merged into one
> function with a leading selector parameter, and the calls between its members
> become branches:
>
> ```text
>   __tramp$is_even$is_odd(__sel: i64, n: i64) -> i64 {
>     tramp_dispatch00(%0 __sel, %1 n):  condbr %0 == 0, bb1(%1), bb5(%1)
>     is_even$else3():                   br bb5(%10)   <- was `call @is_odd`
>     is_odd$else7():                    br bb1(%19)   <- was `call @is_even`
>   }
>   def is_even(n) { __tramp$is_even$is_odd(0, n) }    <- thin forwarder
> ```
>
> The originals survive as forwarders, so non-tail calls, function values and
> anything referring to them by name keep working; only the depth changes.
>
> **Measured:** `is_even(100000)` and `sum_even(100000, 0) == 5000050000` both
> run interpreted, where they previously stopped at "call depth exceeded 250".
> They already passed *natively* before this — because clang applied its own
> tail-call optimisation to the emitted IR. That is the more interesting half of
> the bug: the two backends disagreed about how deep a program could go, and the
> native pass was luck rather than a property of the language.
>
> **Limits, deliberately:** the members of an SCC must share one parameter list
> (same arity, same types) and one return type — that is what lets a single
> merged signature serve all of them. Where they differ, the merged function
> would need a synthesised dummy for every slot the entering member does not
> supply, and for `str`, records or lists there is no dummy to synthesise; such
> an SCC is declined rather than merged wrongly (asserted by
> `mismatched_signatures_are_declined_but_still_correct`). A call whose result is
> used before being returned — `n * fact(n - 1)` — is not a tail call in the
> first place and is untouched.
>
> **Tested by** `tests/tail_call_elimination.rs` (10 tests, in the Rust suite so
> CI actually runs them) and `tests/test_tco_mutual.iris`.

### Original report

`tests/test_tco.iris` was titled "Test tail-call optimization (TCO) in the
interpreter" and commented "deep recursion that would overflow the stack without
TCO". It demonstrated no such thing.

`sum_to(50000)` runs only with `--max-depth 100000`. It genuinely builds 50,000
interpreter frames; at the default limit it stops with
`call depth exceeded 250`. Nothing is being optimised — the test passed
historically because the depth limit used to be 5,000 and the recursion fitted
under it.

There is no `musttail` in codegen either, so the native backend does not do it
in the compiled path.

`iris-claims` already listed TCO as at risk of overstatement, noting the test
"says in the interpreter". That caveat was too generous: the interpreter does
not do it either.

The test now asserts tail-recursive *arithmetic* at depths inside the default
limit, which is what it can honestly check, and says plainly what it does not
show. A real TCO test would recurse unboundedly in constant stack.

**Status:** open as a feature. Closed as a claim -- do not describe IRIS as
having TCO.

---

## Test-suite audit, 2026-08-16

> **Resolved for RC1 on 2026-09-10.** The historical counts and categories
> below describe the audit that found this debt. The current corpus contains
> 155 `.iris` files, has an empty non-asserting backlog, and is executed by the
> Rust corpus gate. Five intentional negative programs use checked compile-fail
> directives. The obsolete module, `par_map`, nursery, and refinement-syntax
> fixtures were either rewritten to supported RC1 syntax or removed; native
> typed `par_map`, task groups, `select`, and timed receive now pass end to end.

Of 154 `.iris` files under `tests/`, 33 asserted anything. Converting them
surfaced something the count alone hid: **20 of the 121 non-asserting files do
not run at all.**

| Category | Count | Notes |
|---|---|---|
| Expected failures | 6 | borrow, move, exhaustiveness, strict-effects -- correct behaviour, need an expected-failure list rather than assertions |
| Needs a type annotation (#14) | 5 | `heap_new`, `set_new`, `container_count` -- a type parameter appearing only in the return type |
| Real syntax/feature gaps | 6 | `where` refinement clauses, two module forms, `par_map`, `nursery` arity |
| Other | 3 | no `main`; a genuine `CmpLt on Struct and Str` type bug; and #35 |

Two of these had been broken since they were written. `test_heap_min.iris` and
`test_generic_mod.iris` both called `heap.heap_new(0)` with an argument when the
signature takes none, so neither had ever compiled. Nothing globs `tests/*.iris`,
so a file that could not be parsed sat in the tree indistinguishable from a
passing one — which is the same failure as a test that asserts nothing, one level
further down.

---

## 36. Higher-kinded type parameters could not be inferred from arguments — **FIXED**

> ```iris
> def ident[F[_], T](c: F<T>) -> F<T> { c }
> ident(some_list)   // was: "cannot infer type parameter T -- no argument mentions it"
> ```
>
> **Two causes, both in the monomorphiser.** `extract_from_ast_type` had no
> case for a higher-kinded parameter -- and its caller built the list of
> bindable names with a filter keeping only `AstGenericParam::Type`, dropping
> every `Hkt` entry, so `F` was excluded from the names it was permitted to bind
> at all. Substitution had the mirror problem: rebuilding `F<T>` only knew how
> to form a user record name like `Box__i64`, so a bound `F` naming a builtin
> constructor produced a struct defined nowhere -- the same shape as #14.
>
> A constructor now binds to a nameless-field struct marker (the convention
> already used for unsubstituted type parameters) and `F<T>` rebuilds
> `list<T>`, `option<T>` or `map<K,V>` directly. Decomposition handles list,
> option, map and monomorphised user records.
>
> Verified in `tests/test_hkt_inference.iris`: inference over list and option,
> at `i64` and `str`, with the returned `F<T>` rebuilt correctly and earlier
> instantiations undisturbed. 8 of 8 interpreted, 4 of 4 native.
>
> **Two limits remain, and neither is an HKT defect:**
> - A multi-parameter HKT record (`W[F[_], A]`) works most of the time but is
>   still non-deterministic through the mangled-name ordering in #21.
> - Traits accept no generic parameters at all -- `trait Container[T]` is a
>   parse error exactly like `trait Mappable[F[_]]`. Type classes over a
>   constructor need **generic traits**, which is a separate feature.

### Original report

```iris
def passthrough[F[_], T](c: F<T>) -> F<T> { return c }

val lst: list<i64> = list();
passthrough(lst)
// error: cannot infer type parameter `T` for `passthrough` -- no argument
//        mentions it, so annotate the binding
```

The parameter type `F<T>` plainly mentions `T`; the compiler cannot decompose a
concrete `list<i64>` into `F = list, T = i64`. The diagnostic is also wrong
about the cause, and suggests an annotation that cannot help -- `passthrough`
returns `F<T>`, but `container_count` returns `i64`, so there is no binding
whose annotation would resolve anything (#28 again).

**What does work** is declaration plus *explicit* instantiation:

```iris
record Wrapper[F[_], A] { value: F<A> }
val w: Wrapper<Box, i64> = Wrapper { value: Box { item: 100 } }   // fine
```

`tests/test_hkt.iris` uses exactly that form, which is why HKT was graded
"Actually supported -- safe to claim". The grading needs narrowing: **HKT is
supported for declaration and explicit instantiation, not for inference.** A
function generic over a container cannot be called without spelling out its type
arguments, which is most of the reason to want HKT.

`tests/test_box_test.iris` claimed to demonstrate the inference case and had
never compiled. It now asserts the forms that work and documents the gap.

**Status:** open.

---

## 37. Traits accepted no generic parameters — **FIXED**

`trait Container[T]` was a parse error, exactly like `trait Mappable[F[_]]`.
`parse_trait_def` went straight from the trait name to `{`. There were no type
classes of any kind — so the "no type classes over a constructor" limit recorded
when rating HKT was not an HKT gap at all, but a missing feature underneath it.

**Fixed.** Traits parse `[params]` using the same parser functions and impls
already use, so `F[_]` is accepted wherever `T` is. Impls gained the matching
half: `impl Container[i64] for IntBox` parses its trait arguments.

`impl Mappable[list] for ListHolder` needed one special case — `list` binds `F`
to a *constructor*, which is not a complete type, and `parse_type` would demand
`list<...>`. A bare name followed by `,` or `]` is read as a constructor.

Dispatch needed no change: it already keys on the concrete type and method name,
and an impl supplies concrete signatures. The trait's parameters are interface,
not dispatch.

Asserted in `tests/test_generic_traits.iris`, both backends.

---

## 38. An impl target cannot be a generic type — **FIXED**

> Records and choices of your own with type parameters followed on 2026-12-24;
> see #228.
>
> ```iris
> impl Sized2 for list<i64>   { def sz(self) -> i64 { list_len(self) } }
> impl Sized2 for option<i64> { def sz(self) -> i64 { if is_some(self) { 1 } else { 0 } } }
> ```
>
> **Three changes, and the third was the hidden one.**
>
> 1. *Parser* — `for` accepted only a bare type name. It now parses type
>    arguments, building `list<T>`, `option<T>` and `map<K,V>` as their own AST
>    forms.
> 2. *Lowering* — dispatch resolved the bare name, so `list` became
>    `IrType::Infer` and matched nothing. It now lowers the whole target, and
>    the mangled name includes the arguments, or two impls of one trait at
>    different element types would collide on one symbol.
> 3. *Method-call lowering* — **the receiver had to be a struct.** An impl on a
>    container was registered in `trait_dispatch` and then never consulted; the
>    call was rejected before reaching it. This is why the first two changes
>    alone produced no visible effect.
>
> `val n: option<i64> = none()` produces `option<_>` — the annotation does not
> reach the `none()` call — so dispatch tries an exact match first and falls
> back to the constructor alone, but only when exactly one candidate matches.
> Impls for `option<i64>` and `option<str>` therefore cannot silently resolve to
> whichever was registered first.
>
> Asserted in `tests/test_impl_on_container.iris`, both backends.
>
> **Generic element types now work too.** `impl[T] Sized2 for list<T>` was being
> caught by the blanket-impl path, which enumerates the concrete types
> satisfying a trait bound — a bound it does not have — so it found none and
> emitted nothing. But a generic *target* is not a blanket impl: the parameter
> belongs to the container, not the impl, and the body is usually indifferent to
> it (`list_len` works for any element). It is now registered **once** against
> `list<_>`, and dispatch treats a type-parameter marker (a struct with no
> fields, the lowerer's existing convention) as a wildcard.
>
> The widening is safe because it is consulted only after an exact match fails,
> and only when exactly one candidate matches — it can rescue a lookup that
> would otherwise fail, never redirect one that would have succeeded.
>
> `src/stdlib/container.iris` is the result: `Sized` and `Countable` across
> `list` and `option`, each impl written once. Asserted in
> `tests/test_container.iris`, both backends.

### Original report

```iris
impl Sized2 for list<i64> { ... }          // parse error: expected '{', found '<'
impl[T] Sized2 for Wrap<T> { ... }         // same
impl Sized2 for Wrap { ... }               // parses, then: undefined function 'Wrap__i64_...'
```

`parse_type_name_str` accepts only a bare type name after `for`, and the third
form parses but is never monomorphised per instantiation.

**This is what blocks a container-generic standard library.** With #36 and #37
in place, a function generic over `F` can *consume* an `F<T>` and *return* the
same `F<T>`, but it cannot construct an `F<B>` — there is no way to give `list`
and `option` a shared interface, because neither can be the target of an impl.
So `map`, `filter` and `fold` still have to be written once per constructor.

Fixing it needs two things: an impl target that may carry type arguments, and
monomorphisation of impl methods per instantiation of the target — the machinery
that already exists for blanket impls, applied to the target rather than to the
impl's own parameters.

**Status:** open. This is the remaining step for "generic functions over
containers" in the useful sense.

---

## 65. `--strict-effects` does not see through a function-valued parameter — **FIXED**

> **Fixed 2026-08-29.** Function types now carry effect rows:
> `|i64| -> i64 effect io` for a concrete row and
> `|i64| -> i64 effect E` for a row variable. Strict checking now:
>
> - includes calls through function-valued parameters in the enclosing
>   function's inferred effects;
> - binds `E` to the actual closure/function row at each higher-order call;
> - rejects an effectful callback passed to a pure callback parameter (`E0304`);
> - rejects a callback whose effects cannot be proven (`E0305`); and
> - resolves public brought higher-order functions before checking contracts.
>
> `tests/effect_clauses_survive_mangling.rs` covers the original unsound form,
> positive row polymorphism, a pure caller receiving an I/O callback, and the
> pure-candidate contract used by `std.speculation`.

### Original report

Verified 2026-08-20. This was the remaining hole in the allocation-freedom
proof, and a different mechanism from #64.

```iris
def noisy(x: i64) -> i64 effect io { println("noisy"); return x }

// Declares nothing. Performs `io` by calling its own parameter.
def hidden(f: |i64| -> i64) -> i64 { return f(1) }

def main() -> i64 effect io {
    val g = |x: i64| noisy(x);
    val r = hidden(g);
    return 0
}
```

This compiled and ran under `--strict-effects`, printing `noisy`.

`f` is a parameter, not a function name, so the callee collector has no name to
record and the call contributes no edge. Unlike #64 this cannot be fixed by
recording a name — there is no name. It needs the *callee's* effects to be part
of the parameter's type.

The machinery for that is already half-present: `EffectRow` distinguishes
concrete effects from **effect variables** (an all-uppercase name is parsed as a
variable), and `instantiate` substitutes them at a call site. What is missing is
giving a function-typed parameter an effect variable and binding it to the
argument's row where the call is made — effect polymorphism, e.g.
`def hidden(f: |i64| -> i64 effect E) -> i64 effect E`.

The implemented surface is:

```iris
def apply(f: |i64| -> i64 effect E) -> i64 effect E { return f(1) }
```

The old unannotated type is a pure callback contract, so passing `noisy` to it
is now rejected even when the outer caller itself permits I/O.

---

## 64. `--strict-effects` does not see through a method call — **FIXED**

> **Fixed** on 2026-08-20. `def sneaky(xs: list<i64>) -> i64 { xs.size() }` is
> now rejected — "has effect `alloc` from callees but no explicit `effect`
> clause" — and declaring `effect alloc` compiles it.
>
> **The diagnosis in the original report below is wrong**, and worth correcting
> because it pointed at the harder half of the problem. It blamed ambiguity
> between impls: the bare method name mapping to whichever impl was parsed last.
> That ambiguity is real, but it was not the cause.
>
> The `MethodCall` arm of the callee collector walked into the receiver and the
> arguments and then **dropped the call itself**. `xs.size()` contributed
> *nothing* to the call graph — there was no edge to be ambiguous about. The
> comment above it said "look up by method name only; impl resolution happens at
> monomorphization", which describes an intent the code did not carry out.
>
> Two changes:
>
> 1. A method call records its method name as a callee. The name is unresolved
>    at this point — the pass runs on the AST, before types exist — so it is
>    recorded bare. This also covers extension methods, where `x.f()` is a call
>    to a module-level `f` whose first parameter is `x`'s type.
> 2. A bare method name becomes an **alias node** whose callees are every impl
>    defining it, so its row is their *union* rather than one arbitrary impl's.
>    Conservative by construction: a union can add effects, never hide one — the
>    right direction for a checker whose purpose is proving an absence, where a
>    false positive costs an `effect` clause and a false negative costs the
>    guarantee. Skipped when a real top-level function owns the name, so a
>    `def size(...)` is never shadowed by an impl method.
>
> The second consequence in the report is fixed by the same change:
> `container__total_size` and `container__is_singleton` call `a.size()` and
> correctly declare `effect alloc`; they no longer draw "declares effect `alloc`
> that the body doesn't use".
>
> **Verified beyond the reported case.** Closures (`val f = |x| { println(..) };
> f(1)`) and `dyn Trait` dispatch (`s.say()`) are both caught — the first
> because a closure body is walked in place, the second because it is a method
> call. Neither was checked before.
>
> **Still open: #65**, a different mechanism found while verifying this one.
> Effects reached through a *function-valued parameter* are still invisible.
>
> Sweep before committing: all 219 `.iris` files under `tests/` and `examples/`;
> one file reports effect diagnostics and it is the intentional negative test.

### Original report

Verified 2026-08-20. This one is a hole in the guarantee, not a nuisance.

```iris
bring std.container

// Declares nothing at all. Calls a method that allocates.
def sneaky(xs: list<i64>) -> i64 {
    return xs.size()
}
```

`xs.size()` resolves to `Sized__list__size`, whose body calls `list_len` and
which correctly declares `effect alloc`. `sneaky` declares no effects. Under
`--strict-effects` this **compiles and runs**.

The cause is in `EffectChecker::build_call_graph`. A call site records the bare
method name (`size`), not the impl it resolves to — the checker runs on the AST,
before types exist, so it cannot tell which `size` is meant. The graph then maps
the bare name to *one* impl's callees, because each impl inserts under the same
key and the last one wins. With `Sized for list<T>` and `Sized for option<T>`
both defining `size`, `size` resolves to whichever was parsed last.

Two consequences, in increasing order of seriousness:

1. **False-positive warnings.** `container__total_size` and
   `container__is_singleton` call `a.size()` and correctly declare
   `effect alloc`, but strict mode reports "declares effect `alloc` that the
   body doesn't use". The clause is right and the checker is wrong. Do not
   "fix" these by deleting the clause.
2. **Under-reported effects.** The example above is the real problem. An
   allocation reached through method-call syntax is invisible, so a function can
   be certified allocation-free while allocating.

**This bounds the headline claim.** "A function with no `effect` clause that
compiles under `--strict-effects` has been proven to allocate nothing, do no
I/O and call nothing external anywhere in its reachable call graph" holds only
for call graphs built from **direct calls**. Any `x.method()` in the graph
breaks it. Say so whenever the claim is made, until this is closed.

A sound fix needs the call site's receiver type, which means resolving method
calls before or during effect checking, or moving the check after lowering where
`trait_dispatch` has already resolved them. A cheap partial improvement — union
the callees of every impl defining a given method name instead of letting the
last one win — would be conservative in the right direction and would fix (1),
but it does not fix (2), because the bare-name entry is not consulted for a name
that has no top-level function.

Found while fixing #39: correcting the name lookup made the checker read impl
clauses for the first time, and these two warnings were what it said next.

---

## 39. Effect clauses are dropped when an impl method is mangled — **FIXED**

> **Fixed** on 2026-08-20. `std.container` compiles and runs clean under
> `--strict-effects`.
>
> The clause was never dropped. `EffectChecker::find_function` looked an impl
> method up by **splitting the mangled name on `__`** — and that stops working
> the moment a module prefix is present, because a module prefix is itself
> joined with `__`. `container__Sized__list__size` split into
> `("container", "Sized", "list__size")`, matched no impl, and the method's
> declared effects were therefore never read. Every trait method in a brought
> module was treated as `pure`.
>
> The same file *constructs* that name correctly in two other places. The fix is
> to build it in one place and compare, rather than parse it back — a name is
> not a data structure, and reconstructing one by string surgery only works
> until a component contains the separator.
>
> **Fixing it immediately found three wrong clauses in `std.container`**, which
> is the point: the checker had never read them. The `option` impls declared
> `effect alloc` while actually performing `throw` — they call `unwrap` and
> never touch the heap. They said `alloc` only because the `list` impls above
> them do. `Sized for option<T>` is now unannotated (pure), `Countable for
> option<i64>` declares `throw`, and the `Countable` trait declares
> `alloc, throw` as the upper bound its implementations may reach.
>
> `tests/effect_clauses_survive_mangling.rs` covers all three: the original
> E0302, the clause/body agreement, and — because a regression test for a
> checker is worth nothing if the checker stops checking — that strict mode
> still rejects an undeclared effect.
>
> **This did not make `--strict-effects` sound.** See #64, filed from the same
> session: effects reached through method-call syntax are still not tracked.

### Original report

`src/stdlib/container.iris` declares `effect alloc` on every method that calls
`list_len`, and on the trait declarations too. Compiling anything that brings it
prints:

```
error[E0302]: function `list_len` requires effect `alloc`
              but caller `container__Sized__list__size` has effects `pure`
```

The clause is present and correct in the source; it does not survive the rename
into a module-prefixed, trait-mangled function, so the checker sees every impl
method as `pure`.

Currently warnings only, so programs still run. **Under `--strict-effects` they
would be build failures**, which makes this a blocker for the one claim the
effect system exists to support: that a control path can be proven to allocate
nothing. Any trait method would fail that proof regardless of what it does.

**Status:** FIXED.

---

## 40. ROS 2 subscriptions returned nothing, or the wrong thing — **FIXED**

Three defects, all found by running against a live ROS 2 Humble install.

**(a) Inverted success convention.** All six `take_*` functions tested
`rc == 0` while the bridge returns **1** on success. A successful take produced
`none()`; a *failed* take produced `some()` wrapping whatever was in the
out-cell — so a subscription could report a reading it never received. These
were the six functions graded *Present, not Verified* earlier in the session.

**(b) Wrong register class.** `iris_rcl_publish_float64` was declared to take a
`double`, but `iris_ffi_call_i64` dispatches through an all-integer function
pointer, so on x86-64 Windows the value was read from XMM1 rather than RDX. The
IRIS side already scaled by 1e8 to work around exactly that, and the C side
never unscaled it. Published `42.5` arrived as `1.00138e-307`.

**(c) The interpreter passed strings as null.** `i64_arg` returns 0 for a
`Str`, so `node_create(ctx, "probe", "")` was called with two null pointers.
Zero-argument calls worked, which made it look like the interpreter could not do
FFI at all rather than that it could not pass strings. Interpreter-side mirror of
#33; both backends now marshal identically.

**Verified** end to end on both backends — publish, wait, take for `Float64`,
`Int64` and `String`, asserting the values. `examples/10_ros2/roundtrip.iris`.

---

## ROS 2 — regraded 2/10 → 4/10, 2026-08-16

> Superseded 2026-10-18: `std.ros2` now runs on rclcpp, rclcpp_action,
> rclcpp_lifecycle and tf2_ros; current grades are in
> [ros2-build.md](ros2-build.md) and the remaining limits in #74.

| | Status |
|---|---|
| `rcl_init`, node, publisher, subscription | Verified, both backends |
| publish + take: `Float64`, `Int64`, `String` | Verified, values asserted |
| `Vector3`, `Twist`, `Pose` | Present, untested |
| QoS profiles | Absent |
| Services (request/response) | Absent |
| Actions | Absent |
| tf2 transforms | Absent |
| Lifecycle nodes | Absent |
| Executors, callback groups, timers | Absent |
| Parameters | Absent |

**IRIS can now sense and command a topic. It cannot drive a robot.** The gap to
10/10 is a robotics stack, not test coverage — services, actions, tf2 and
lifecycle are each substantial features, and several need more than one node to
verify meaningfully.

---

## 41–44. Five FFI and HTTP defects found by exercising the modules — **FIXED**

Taking `std.ffi` and `std.http` to full coverage meant calling every function
against something real: a purpose-built test library, a live Python, and a local
echo server. That found five defects, none visible from reading the code.

**#41 — `lib_open` returns different sentinels per backend.** A missing library
gives `-1` interpreted and `0` natively. `std.ros2` guarded only on `== -1`, so
natively a failed open passed the guard and every later call failed separately,
far from the cause. Guards now reject both.

**#42 — `std.http`'s client wrappers were unbounded recursion.**

```iris
pub def http_get(url: str) -> str effect net { return http_get(url) }
```

A self-call, not a forward. It worked only while a builtin silently beat a
same-named user function; once that was fixed (#15) every call recursed to the
depth limit. The four wrappers added nothing — the builtins are already
available — and are deleted.

**#43 — `http_request` dropped its body unless the method was `POST`.** The
interpreter attached a body only for that exact verb, so `PUT` and `PATCH` sent
a well-formed request with no payload; the server answered 200 and the caller
could not tell. Now keyed on whether there *is* a body.

*Fixed natively:* `iris_http_request` in `src/runtime/iris_runtime.c` now formats
the HTTP request line using the exact method verb passed (`PUT`, `PATCH`, `DELETE`,
`POST`, `GET`), attaching headers and payload appropriately.

**#44 — native `py_call1` did not quote its argument.** It generated
`basename(/a/b/c.txt)`, a `SyntaxError`. The interpreter quoted it, so the
backends disagreed on every non-numeric argument.

**Also fixed, both in the interpreter's FFI:** a `f64`-returning call read RAX
instead of XMM0 (`call_f64` returned `6.95e-310` instead of `4.5`), and the
`rust_call_*` family was left out of #33's argument-array packing, so
`rust_i64` and `rust_f64` crashed natively. The second is the more instructive:
fixing that class by enumerating names got it wrong twice.

`std.ffi` is now **27/27** covered, `std.http` **12/12**, both backends.

---

## Verified working

Confirmed correct by running and asserting output:

- Labelled `break` / `continue` on `loop`, `for`, `while`
  (`examples/01_basics/labeled_loops.iris`)
- Struct patterns, or-patterns, range patterns, guards
  (`examples/04_types_and_traits/struct_patterns.iris`)
- Extension methods, including chaining and on user records
  (`examples/02_functions/extensions_and_defaults.iris`)
- Default record fields, including partial override (same file)

---

## 45. The LLVM C API emits an object that will not link — **FIXED**

The handwritten LLVM C binding had three ABI/ownership defects: it declared
`LLVMBool` as Rust `bool`, declared
`LLVMTargetMachineEmitToMemoryBuffer` with four parameters and a buffer return
value instead of its real five-parameter out-buffer signature, and freed a
memory buffer already consumed by `LLVMParseIRInContext`. It also cleared the
module data layout instead of preserving the target layout.

Those defects are fixed. Object emission now uses the correct C ABI, disposes
the target machine, and validates the COFF/ELF/Mach-O/Wasm container header
before accepting LLVM's output. A conditional regression emits a real object
whenever `LLVM-C` is installed; pure tests always pin the format guard.

Link error surfacing is **fixed**: non-zero status and stderr propagate, and
timestamp/PID-salted build directories avoid Windows locking collisions.

As of 2026-08-30, the production Windows path emits COFF in process through the
LLVM C API and links directly with `ld.lld`; it does not fall back to Clang.
Startup objects, MinGW/UCRT libraries and runtime support are resolved
explicitly. `tests/direct_mingw_lld_link.rs` covers successful linking and the
hard failure when a required direct-link input is missing.

The checked-in `x86_64-pc-windows-gnu` runtime objects were regenerated from the
final C sources with hash `8cdf7d781b94f016`. A follow-up build emitted no stale
warning, and a native AIS v2 fixture reported both the prebuilt-runtime path and
direct `ld.lld` linking. This closes the C-compiler-free MinGW lifecycle for the
supported host target.

---

## 46. `set_result` silently skipped 34 of 134 instructions — **FIXED**

> **Fixed** on 2026-08-16 in `src/pass/inline.rs`. The catch-all is gone: every
> variant is now listed, so adding an `IrInstr` fails the build here instead of
> silently doing nothing.

`set_result` renumbers an instruction's result when a function's body is copied
into another. It matched 100 of the 134 `IrInstr` variants and ended in
`_ => {}`. Five of the 34 it skipped — `TapeRecord`, `Backward`, `TapeGrad`,
`SparseNnz`, `ResumeCont` — **do** define a result, so a callee containing any of
them kept the *callee's* `ValueId` after being inlined into a caller that numbers
its values independently.

`nnz` in a one-line helper was enough to trigger it:

```iris
def count_nz(a: [i64; 6]) -> i64 { val s = sparsify(a); return nnz(s) }
```

```text
error[E0202]: [after inline] main: block0 instr17 operand[0] = %28
              not defined in function 'main'
```

So any function calling a small helper that used `nnz`, the autodiff tape, or
`resume` failed to compile. `InlinePass` inlines single-block callees of ten
instructions or fewer, which is exactly the shape such helpers take.

Found while building the mutual-recursion trampoline (#35), which renumbers
values the same way and would have inherited the identical hole.

**This is the fifth defect of this shape** — an enumeration a human has to
remember to extend, which was wrong every time it mattered (see #33, #42, and
the `iris_select` / `json_stringify` argument-count mismatches). The pattern is
now explicit in the fix: prefer an exhaustive match that breaks the build over a
catch-all that absorbs the next variant silently. `apply_replacements` in
`src/pass/opt.rs` was checked at the same time and is genuinely exhaustive
(134/134, no catch-all).

---

## 47. Every thread reserves 12.6 MB for an autodiff tape it never uses — **FIXED**

> **Fixed** on 2026-08-16. The tape is now allocated lazily in 4096-node chunks
> instead of as a fixed thread-local array, and is freed on thread exit via a
> pthread TLS destructor (`spawn` calls the user function directly, so there is
> no wrapper to free from; the destructor is the one hook covering every thread
> the runtime creates, including `par_for` workers).
>
> **Chunked rather than a single growable block on purpose:** nodes reference
> their parents by *pointer*, so reallocating one block would invalidate every
> parent pointer already recorded — corrupting the graph silently rather than
> failing. Chunk addresses are stable for the life of the tape. The node ceiling
> and wrap-around behaviour are unchanged.
>
> **Measured, same binaries and method as the original report:**
>
> | | before | after |
> |---|---|---|
> | `.tls$` in `iris_runtime.o` | 12,747,312 | **164,688** (−98.7%) |
> | `iris_runtime.o` | 12,910,081 | **329,192** |
> | a built IRIS binary | 13,035,008 | **453,120** (−96.5%) |
> | peak RSS, 4 threads | 77.4 MB | **6.1 MB** |
> | peak RSS, 64 threads | 808.1 MB | **16.6 MB** (−97.9%) |
>
> Per-thread cost is now ~175 KB, down from 12.2 MB — a 70× reduction. What
> remains is `handler_frames`, a 164 KB thread-local array of the same shape;
> worth the same treatment, but it is 1.3% of what this was.
>
> **Concurrency update:** native `spawn` and task groups are now scheduled on
> the fixed executor rather than creating one OS thread per source-level task.
> (`async def` has since become a compiled state machine that runs on the
> awaiting thread; see #72.) The "concurrency does not scale" warning in the historical
> report below described the pre-fix runtime, not the current native path.
>
> **Correctness verified, not assumed:** `tests/autodiff_tape_chunks.rs` asserts
> gradients through chains of 100, 4095, 4096, 4097 and 5000 nodes — the last
> spanning two chunks, which is precisely where a relocating allocator would
> produce a wrong gradient rather than a crash.
>
> Two **pre-existing** autodiff defects surfaced while verifying this, both
> confirmed identical on the compiler built immediately beforehand: see #48
> (a second `backward()` silently corrupts the first tape's gradients) and #49
> (a tape handle does not survive a function call or a `var`).

### Original report

The reverse-mode autodiff tape is a **statically sized thread-local array**:

```c
#define IRIS_TAPE_ARENA_SIZE 131072
static IRIS_THREAD_LOCAL IrisTapeNode  iris_tape_arena[IRIS_TAPE_ARENA_SIZE];
static IRIS_THREAD_LOCAL IrisTapeNode* iris_topo_buffer[IRIS_TAPE_ARENA_SIZE];
```

`IrisTapeNode` is 88 bytes, so that is 11.5 MB + 1 MB per thread, plus 160 KB of
handler frames — and the object file confirms it exactly:

```text
$ size -A iris_runtime.o
.tls$    12747312        <- 12.7 MB of thread-local storage
.text       86896
```

Every thread pays it whether or not it ever calls `grad`. **Measured**, with a
program whose threads only sleep and send an integer:

| threads | peak working set |
|---|---|
| 4  | 77.4 MB |
| 64 | 808.1 MB |

That is ~12.2 MB per thread by linear fit, against 12.58 MB predicted — this is
committed working set, not merely reserved address space. It also means **every
IRIS native binary is at least 13 MB**; the `tls_cost.iris` test binary, which
spawns threads and adds numbers, is 13,035,008 bytes.

Consequences, in the order they matter:

1. **Concurrency does not scale.** A few hundred `spawn`s exhausts memory on an
   ordinary machine. This undercuts the concurrency story directly.
2. **Embedded and robotics targets are out of reach.** The stated direction
   includes ESP32 and microcontroller-class hardware, where 12.6 MB per thread
   is not a tuning problem but a disqualification.
3. **It contradicts the memory positioning.** IRIS is pitched on deterministic,
   bounded-latency memory; a fixed 12.6 MB per-thread reservation is neither
   deterministic in aggregate nor bounded in any useful sense.

**Do not describe IRIS's concurrency or memory footprint without this number**
until it is fixed.

The fix is to allocate the tape lazily on first autodiff use and grow it from
the heap, rather than reserving the worst case per thread up front; the arena
size should also be tunable rather than a compile-time constant. This is a
runtime change with its own verification needs, so it is recorded rather than
bundled into the tail-call work that found it.

**Found while** deciding whether to commit the prebuilt runtime objects for #45
— a 12.9 MB `iris_runtime.o` was the symptom that led here. Those objects are
therefore **deliberately left uncommitted**: baking a 12.9 MB artifact into git
history is not worth it when the fix should shrink it by roughly 98%.

---

## 48. A second `backward()` silently corrupts the first tape's gradients — **FIXED**

> **Fixed** on 2026-08-16 by pinning leaves. Leaf nodes — the only nodes a
> program holds a handle to after a pass returns — now live in their own region
> that `iris_backward` never recycles. Intermediates still reset, which is what
> keeps a training loop from growing without bound.
>
> `dx` now reports `0` for a pass `x` took no part in, rather than borrowing
> `y`'s answer. Zero is the correct partial derivative here — `x` is not in
> `y2`'s graph — and gradients remain valid for the most recent pass, which is
> the existing epoch semantics.
>
> Exceeding the leaf budget returns NULL (a zero gradient) rather than recycling
> a live leaf: a missing answer, never another leaf's answer reported as yours.
>
> **Tested by** `a_later_tape_does_not_alias_an_earlier_leaf`,
> `the_second_pass_gradient_is_still_correct`,
> `sequential_passes_each_report_their_own_gradient` and
> `multiple_live_leaves_get_distinct_gradients` in
> `tests/autodiff_tape_chunks.rs`.

### Original report

`iris_backward` resets the arena index to zero when it finishes ("deterministic
memory reuse in the next training step"). The next `tape(...)` therefore hands
back **the same node address** the previous leaf is still holding, so the older
handle silently starts reading the newer node's gradient.

```iris
val x = tape(2.0);  val fx = x * x;   val _  = backward(fx);   // d/dx = 4
val y = tape(3.0);  val y2 = y * y;   val _2 = backward(y2);   // d/dy = 6
println("dx=" + to_str(grad(x)) + " dy=" + to_str(grad(y)));
```

```text
dx=6 dy=6        <- dx should be 4
```

No error, no crash — just a wrong number, and one that looks plausible. Any
program running more than one backward pass and reading a gradient from before
the last one gets silently wrong answers. That is the shape of an optimiser loop
that keeps per-parameter handles across steps, which is exactly what the ML
story requires.

The epoch machinery already exists to detect this — `iris_tape_grad` returns 0
when `grad_epoch` is stale — but reuse defeats it, because the recycled node
carries the *new* epoch. A fix has to either stop reusing addresses while
handles are live, or give each node an identity the handle can check.

**Pre-existing**, and confirmed as such: identical output from the compiler
built immediately before the #47 chunked-tape change.

---

## 49. A tape handle does not survive a function call or a `var` — **FIXED**

> **Fixed** on 2026-08-16, in three parts. The cause throughout was that a tape
> handle had no IR type: `TapeRecord`'s result was typed as the *primal*
> (`f64`), so it emitted as `double` and stopped being a handle the moment it
> crossed a block boundary. `IrType::TapeRef` now exists as an opaque pointer
> type, added by declaring the variant and letting the compiler enumerate the
> eight sites that needed an arm.
>
> **Loops.** A taped loop variable carries its handle across the back-edge as an
> extra block parameter beside its primal, in both `while` and `for`.
>
> **Function calls.** A handle cannot be passed in an `f64` parameter, and
> multi-value returns are unsupported (`Return` emits `values[0]` only), so it
> cannot come back out either. A call carrying a taped argument is therefore
> lowered *inline*. `tape_nodes` is keyed by `ValueId`, so binding the callee's
> parameters to the caller's argument values carries the mapping across for
> free — no specialised function, no new instruction, no runtime change.
>
> Inlining is gated by a **whitelist** of expression and statement forms rather
> than by scanning for `return`. A `return` is reachable only through a block,
> and blocks appear in just two expression forms — but finding those means
> recursing through every variant, and the nearest existing walker covers 33 of
> roughly a hundred. Missing one branch would inline a body whose `return`
> terminates the *caller*: a miscompile. The whitelist inverts the failure — an
> unrecognised form declines the inline and the program gets the same error it
> did before. Recursive taped calls are declined by a guard stack.
>
> **`if` expressions.** Found while testing the above and confirmed to fail with
> no helper and no inlining involved, so it was its own defect: a taped `if`
> merges its arms through a block parameter, dropping the handle exactly as a
> loop back-edge did. Branch arguments are emitted before the sibling arm has
> been lowered, so `IrFunctionBuilder::append_br_arg` extends them once both
> arms are known. Threaded only when *both* arms are taped — a one-sided graph
> would silently drop the other path's gradient.
>
> **Interpreter frames.** The IR interpreter previously stored tape parents as
> frame-local `ValueId`s. Calls use a fresh interpreter/SSA namespace, so a
> returned node pointed into a destroyed callee frame and gradients through
> helpers or loop-carried calls became zero. Interpreted tape nodes now embed
> uniquely identified parent values, making the graph self-contained across
> calls and block iterations.
>
> Hand-built IR can also name an ordinary primal `ValueId` as a tape parent and
> later query that same ID. The interpreter now creates a stable synthetic leaf
> for that form. These aliases are invalidated whenever a loop re-executes an
> SSA instruction, so a dynamic value from iteration N cannot be reused as the
> parent for iteration N+1. The 17 operation-level reverse-mode tests and the
> call/loop graph-preservation tests cover both representations.
>
> So a real training step now works end to end:
>
> ```iris
> def mse(pred: f64, target: f64) -> f64 { val d = pred - target; d * d }
>
> val w = tape(1.0);
> var total = tape(0.0);
> for s in 1..5 { total = total + mse(w * to_f64(s), 0.0); };
> val _ = backward(total);      // loss 30, grad(w) 60 — both asserted
> ```
>
> **Tested by** 24 tests in `tests/autodiff_tape_chunks.rs`. The tests include
> direct interpreter coverage for graph preservation across a function call
> and loop-carried values. The three native lowering tests that
> matter most are the declines: a helper containing `return` must not be inlined
> (asserted by its caller running to completion), a recursive taped call must
> terminate, and untaped calls and loops must be bit-for-bit unaffected, since
> the threading touches every loop and every call the lowerer emits.

### Original report

Reverse-mode AD works only on straight-line code inside a single function.
Passing a taped value to a function, or accumulating into a `var`, loses the
handle and native codegen rejects the program:

```iris
var acc = tape(0.0);
while i < 10 { acc = acc + z * z; i = i + 1; };
val _ = backward(acc);
```

```text
error[E0300]: reverse-mode AD backward requires a lowered tape handle;
              use tape(...) on leaf values before calling backward(...)
```

The message is misleading: `tape(...)` *was* called on the leaf. What actually
failed is that the handle did not survive the reassignment.

This rules out the ordinary shapes of a training loop — accumulating a loss over
a batch, or computing it in a helper — so reverse-mode AD cannot currently
express a loop-accumulated loss. Forward mode (dual numbers) is unaffected.

**Do not describe reverse-mode autodiff as usable for training** without this
limit stated alongside.

**Pre-existing**, confirmed against the pre-#47 compiler.

---

## 50. The prebuilt runtime generator never ran, and its hash tracked the checkout — **FIXED**

> **Fixed** on 2026-08-16. Two independent defects in the same mechanism, both
> of which made the shipped prebuilt objects useless without ever failing
> loudly. The build printed
> `prebuilt runtime for x86_64-pc-windows-gnu is stale (built from different C
> sources) — falling back to compiling it`, which reads like a warning about
> *those* objects rather than a defect in the machinery that produced them.
>
> **Regenerated and exercised on 2026-08-30:** the MinGW object set records
> `8cdf7d781b94f016`; an environment-clean follow-up Cargo build accepted it,
> and native IRIS compilation printed `using prebuilt runtime objects` before
> linking directly with `ld.lld`.

**The generator never re-ran.** `IRIS_GENERATE_PREBUILT` had no
`cargo:rerun-if-env-changed` declaration, so setting it did nothing: cargo
considered the build script fresh and skipped it. The generator only ran when
some *other* build-script input happened to change in the same invocation.

Every "regeneration" after the first was therefore a no-op. The objects
committed alongside the #48 leaf-pinning fix were built from the *pre-#48* C
sources — a runtime without the fix. Nothing announced this; the objects were
simply never rebuilt. It was caught only because the hash check refused them,
which is the one part of this mechanism that worked as designed.

**The hash described the checkout, not the content.** `runtime_sources_hash`
read raw bytes of text files that git rewrites on checkout (`core.autocrlf`).
The working tree ends up with *mixed* line endings — some files rewritten,
some not — so the recorded hash matched neither the LF nor the CRLF form of any
committed revision:

```text
recorded          5c50191b539dd4dd
on-disk (mixed)   6096bb856166d794
HEAD as LF        5f0dc3ff0a95f4dc
HEAD as CRLF      ee064f4487b65ae0
```

Even with the generator fixed, a set generated on one machine would be rejected
on any machine with a different `autocrlf` setting — which defeats the entire
purpose of shipping the objects, since the point is that a *user* needs no C
compiler. The hash now normalises CRLF to LF before hashing, and
`.gitattributes` pins the runtime sources to LF so the compiled objects are
reproducible too.

**Consequence for anything claimed earlier:** a suite run that reported
"using prebuilt runtime objects (no C compiler required)" was accurate for that
run, but the claim that this made the result *reproducible from a clean
checkout* was not — on a fresh clone the hash would not have matched and the
build would have fallen back to compiling. Do not describe IRIS as
C-compiler-free until a clean clone has been observed accepting the prebuilt
set.

---

## 51. Three corpus files crash natively; a `ptr` result is printed as `i64` — **FIXED**

> **Fixed** on 2026-08-17. All three files run and assert, and are off
> `KNOWN_BROKEN`. It was not one defect but five, each found by fixing the one
> in front of it.
>
> **1. `Print` chose its helper from the IR type.** An `option<i64>` is a boxed
> value emitted as `ptr`, so selecting `iris_print_i64(i64 …)` produced invalid
> IR; clang rejected the module and the eval fallback then crashed, which is why
> the symptom was a segfault rather than a type error. `println` on *any* option
> was broken natively, not just the three constructs reported. A value emitted
> as `ptr` is now boxed and passed to `iris_print`, which dispatches on the tag
> and formats exactly as the interpreter does. `Str` keeps its own helper — it is
> a `ptr` but a raw `char*`, not a boxed value.
>
> **2. `to_str` had the identical defect**, in the sibling function: it
> `ptrtoint`-ed the option and printed the address (`find: 81260032` against the
> interpreter's `find: some(6)`).
>
> **3. `iris_value_to_str` handled no containers at all** — only BOOL/F/I/STR/
> UNIT — so even a correctly boxed option fell to its `<val:N>` default. It now
> formats `some(…)`, `none`, `ok(…)` and `err(…)`, quoting nested strings so
> `err("bad")` is distinguishable from a variant named `bad`.
>
> **4. `GetVariantTag` passed an `i64` to a `ptr` parameter.** A data-free enum
> variant is emitted as a bare tag, and the call did not coerce — though the
> surrounding code was already emitting the `inttoptr` for the same value two
> lines later.
>
> **5. `ProcessExit` was not treated as a block terminator.** It emits
> `unreachable`, but only `Panic` was registered as doing so, so `exit(1)` inside
> an `if` arm produced a block with two terminators. Clang did not diagnose that
> — it crashed outright with a bare stack dump, at every optimisation level
> including `-O0`. Both sites now share one `ends_block_with_unreachable`
> predicate rather than two matches that can drift.
>
> Two further defects surfaced while asserting the fixed files and are recorded
> separately: #60 (method-call sugar drifting from its builtin) and #61 (native
> `json_stringify`).

### Original report

Found by the corpus gate added for #4, on its first native run. The interpreter
sweep had reported these files as passing, because `IRIS_FORCE_INTERP=1`
bypasses codegen entirely.

`test_methods.iris`, `test_move.iris` and `test_pattern_guards.iris` are killed
by a signal (exit 139) under `--emit eval`. For `test_methods` the cause is
visible: native codegen emits invalid LLVM IR, clang rejects it, and the
*interpreter fallback then crashes* rather than recovering — so two defects
stack, and the second hides the first.

```text
module.ll:436:33: error: '%v47' defined with type 'ptr' but expected 'i64'
  call void @iris_print_i64(i64 %v47)
```

Three constructs reproduce the bad IR, all the same shape — a pointer-typed
result passed to the `i64` print helper:

```iris
def main() -> i64 { val s = "hello world"; println(s.find("world")); return 0 }   // option<i64>
def main() -> i64 { val x = some(42); println(x.map(|v: i64| v * 2)); return 0 }  // option<i64>
def main() -> i64 { val c = channel(); c.send(99); println(c.recv()); return 0 }  // chan payload
```

`s.index(0)`, `m.len()`, `m.contains(..)`, `l.get(..)` and `unwrap_or(..)` are
all fine, so this is not "method calls are broken" — it is `Print` choosing its
helper from a type that disagrees with the value's *emitted* type. That is the
same class as the `emitted_types` mismatches fixed under #6 and the
`OptionUnwrap`/`MapGet` eager-unboxing work.

**The fallback crash is the more serious half.** `--emit eval` is documented as
building natively and falling back to the interpreter; a fallback that
segfaults removes the safety net exactly when it is needed.

**Also found:** `tests/test_adaptive.iris` exits 0 natively and 1 interpreted —
the same program, two answers. Recorded here rather than under #34, which is
about the values `std.adaptive` reports rather than about a divergence.

---

## 52. The corpus gate covers only the native backend — **FIXED**

> **Fixed** on 2026-08-17. `tests/iris_corpus.rs` gained
> `the_two_backends_agree`, which runs every corpus file both natively and under
> `IRIS_FORCE_INTERP=1` and asserts the output matches, plus
> `the_known_divergent_list_is_accurate` to keep the exemption list honest.
>
> Asserting the backends *agree* is stronger and cheaper than asserting each
> passes: it catches a regression in either, and it immediately caught `to_str`
> on an option printing a raw address natively while the interpreter printed
> `some(6)` (#51).
>
> The first sweep reported **all 122 files divergent**, which was the check
> working: `iris_codegen:` progress lines were going to *stdout*, so every
> native run began with a line the interpreter never emits. Moving them to
> stderr (#62) took the count to five real divergences, of which one was fixed
> and four are listed with reasons: #34, #55, #61, and `test_quick_wins`
> producing no output under the interpreter.
>
> Cost: the gate now takes roughly twice as long, since each file runs twice.
> That is the price of covering both backends, and it is worth it — every
> hand sweep before this used `IRIS_FORCE_INTERP=1` and so could not see a
> native crash at all.

### Original report

`tests/iris_corpus.rs` runs every `.iris` file through `--emit eval`, which
builds natively. It does **not** also run them under `IRIS_FORCE_INTERP=1`, so
an interpreter-only failure still escapes CI — and #51 shows the two backends
genuinely disagree, in both directions.

Doing both doubles the gate's runtime (currently ~6 minutes for 139 files).
Worth doing, and worth doing as a *divergence* check — asserting the two
backends agree is a stronger and cheaper statement than asserting each
separately passes.

---

## 53. `--emit eval` discards `main`'s return value, so half the documented test idiom does nothing — **FIXED**

> **Fixed** on 2026-08-17. `--emit eval` now exits with `main`'s return value,
> as a built binary already did. Both eval paths document the same output shape
> — printed lines first, then the returned value last — so the final line is the
> value; a non-integer return leaves the exit code at 0.
>
> The immediate effect was to make one silently-failing file visible:
> `test_slice_patterns.iris` returned **16** from `main` (the sum of seven arm
> indices) and had been exiting 0 regardless. It now asserts each helper and
> returns 0.
>
> Every other non-zero exit in the corpus belongs to a file already listed in
> `MUST_FAIL` or `KNOWN_BROKEN`, which is the expected shape: 18 of 139
> non-zero, 17 of them intentional.
>
> This also makes the corpus gate's exit-code check mean something. Before,
> `every_iris_test_runs` could only catch compile failures and crashes; a test
> that detected a wrong answer and reported it through a return code passed.

### Original report

A built binary propagates `main`'s return value as its exit code. `--emit eval`
does not: it prints the value and exits 0 regardless.

```text
def main() -> i64 { println("about to fail"); 1 }

$ iris build rc.iris && ./rc.exe ; echo $?      -> 1     correct
$ iris --emit eval rc.iris ; echo $?            -> 0     value printed, exit 0
```

The consequence is not cosmetic. Both `iris-write-code` and issue #4 tell test
authors:

> Either `assert(...)`, or return a non-zero code on mismatch.

**The second half does not work.** Under `--emit eval` — which is how the corpus
is run — a test that detects a mismatch and returns 1 exits 0 and passes. Of the
80 convertible corpus files, 34 use exactly this idiom, and every one of them
has been silently passing whatever it computed. A failing `assert` exits 1; that
is the only mechanism that actually fails a run.

This also caps what the corpus gate added for #4 can detect: `every_iris_test_runs`
checks the exit code, so it catches compile failures and crashes but *cannot*
catch a wrong answer in a file that reports through a return code.

The guidance has been corrected to say `assert(...)` and nothing else, and the
34 files are being converted. The underlying fix is to make `--emit eval` exit
with `main`'s value, as the built binary already does. That is deliberately not
bundled here: several corpus files return a computed value from `main`
(`test_const_generic` returns 156), so propagating the exit code turns them into
failures that must be fixed at the same time — real work, with its own
verification, rather than a one-line change.

---

## 54. A non-exhaustive `when` on an option is accepted and silently yields 0 — **FIXED**

> **Fixed** on 2026-08-17, for `option` and `result` alike. The covered arm now
> yields its value: `when o { some(x) => x }` on `some(42)` returns 42.
>
> The cause was a type-safety shortcut. A partial match makes the two branches
> disagree in type — the present arm yields its own type, the missing one has
> nothing — so `lower_option_when` forced **both** to unit to keep the merge
> block well-typed. Correctness was traded for typability, and the trade was
> silent: every input returned 0, including the ones the match covered.
>
> Only the *missing* branch now gets a default, of the same type as the arm that
> is present, so the merge stays consistent and the covered arm keeps its value.
> `lower_result_when` had the identical shortcut and the identical fix.
>
> **Since 2026-12-24** a missing arm is an error, E0210 (#223). Until then it
> was accepted, and the uncovered case gave a default of the arm's type.

### Original report

```iris
def test_option_non_exhaustive() -> i64 {
    val o = some(42)
    return when o {
        some(x) => x,
        // no `none` arm
    }
}
```

This compiles, runs, and returns **0**. Two defects, and the second is the
dangerous one:

1. `ExhaustivePass` does not reject the missing `none` arm. `tests/test_option_non_exhaustive.iris`
   exists precisely to check that it does.
2. Worse, the match does not even take the arm that *does* apply. `o` is
   `some(42)`, so the result should be 42. `lower_option_when` computes
   `partial = some_arm.is_none() || none_arm.is_none()` and, when partial,
   yields the unit value instead of the arm's value — so a match missing one arm
   silently returns 0 for **every** input, including the ones it covers.

That is the exact failure mode #4 was raised about: a feature that silently
returns 0 while its test reports success. This file has been in the corpus
reporting success the whole time, because it asserted nothing and because
`--emit eval` ignores `main`'s return value (#53).

The file now asserts the correct answer (42) and is listed in `MUST_FAIL` in
`tests/iris_corpus.rs`, so the corpus gate stays honest: the file is expected to
fail today, and whichever way it is fixed — rejecting the match, or evaluating
the covered arm — it will keep failing until then and can be moved out of the
list when it passes.

The same `partial` logic exists in `lower_result_when`, and **it behaves
identically** -- confirmed:

```iris
val r: result<i64, str> = ok(42);
when r { ok(x) => x, }        // yields 0, not 42
```

So both option and result matches silently discard the covered arm's value when
any arm is missing. Any program that pattern-matches without covering every case
gets 0 rather than a compile error or the right answer.

---

## 55. The value returned by `weak_upgrade` cannot be used — **FIXED**

> **Fixed** on 2026-08-17. It was four independent defects stacked, which is why
> the payload was unreadable on both backends at once.
>
> **1. The interpreter dropped its own target immediately.** `weak_ref` built an
> `Arc`, downgraded it, and returned the `Weak` — leaving the `Arc` to be
> dropped at the end of the arm. The reference dangled instantly, so every
> `weak_upgrade` answered `none`. A registry now holds the strong owner.
>
> **2. The referent's type was never carried.** `weak_ref` recorded
> `WeakRef(Infer)` and `weak_upgrade` returned `option<Infer>`, so the
> downstream `unwrap` defaulted to `i64` and a weak-referenced list came back as
> an integer — `iris_list_len(ptr %v)` handed an `i64`, which is invalid IR.
> Both now carry the real type.
>
> **3. Codegen passed an unboxed container.** `iris_weak_ref(IrisVal* val)`
> stores a boxed value and hands the same box back inside the option; the raw
> container pointer meant the unwrap read a garbage tag.
>
> **4. The boxed value was not refcount-tracked.** `iris_weak_ref_new` only
> registers a weak reference whose target is already in the refcount table, so a
> freshly boxed value was dead on arrival and the upgrade returned `none`. The
> box is now retained.
>
> `tests/test_weak_ref.iris` now reads the payload and asserts its contents on
> both backends — the assertion the file could not previously make.
>
> **Two limits, stated:**
>
> * The referent's type must be known. `val t = list()` leaves it `Infer` and
>   the payload still comes back as an integer; annotate it. Same inference gap
>   as #14.
> * A weak reference never observes its target being collected, so `weak_alive`
>   is always true in the interpreter. Modelling collection needs object
>   identity the interpreter does not have — values are cloned, so there is no
>   single owner to outlive. **Do not describe weak references as observing
>   liveness.**

### Original report

`weak_ref` and `weak_alive` work. `weak_upgrade` returns a `some(...)`. But the
payload inside it cannot be touched:

```iris
val t = list(); list_push(t, 42);
val w = weak_ref(t);
val o = unwrap(weak_upgrade(w));

list_len(o)        // segfault, both backends
list_get(o, 0)     // segfault, both backends
type_of(o)         // error
list_len(t)        // fine -- the original handle is unaffected
```

So a weak reference can be created, checked for liveness and upgraded, and then
the result is unusable — which is the only reason to upgrade one.

`tests/test_weak_ref.iris` reported success throughout, because the only thing
it did with the upgraded object was pass it to `type_of` inside a `when` arm and
print the result. It never indexed it, never took its length, and asserted
nothing. Adding `assert(list_len(obj) == 2)` while converting it for #4 is what
surfaced this.

**Any program using `weak_ref` crashes the native backend.** Even without
touching the payload, a `weak_ref` + `weak_upgrade` sequence dies with
`0xc0000005` (access violation) and only completes because `--emit eval` falls
back to the interpreter. So weak references have never worked natively at all;
the fallback has been hiding it, and `tests/test_weak_ref.iris` reported success
throughout because it asserted nothing.

Reading the payload (`list_len`, `list_get`) crashes the interpreter too, so
there are two layers: a native crash for any use, and a representation problem
for the upgraded value on both backends.

The test now covers the surface that survives and states this limit, so the file
is honest rather than silently passing.

**Do not describe weak references as usable** until the payload can be read.

---

## 56. Comparison operators do not dispatch to their `Ord` impl — **FIXED**

> **Fixed** on 2026-08-17. `op_trait_method` mapped only the five arithmetic
> operators and sent everything else to a `_ => None`, so `<`, `<=`, `>`, `>=`,
> `==` and `!=` never looked for a trait impl at all. The dispatch machinery was
> right there and correct; it was simply never reached.
>
> All six now map (`Eq::eq`/`ne`, `Ord::lt`/`le`/`gt`/`ge`), and the match is
> exhaustive rather than defaulting — `And`/`Or` are listed as deliberately
> non-overloadable, since a method call would evaluate the right operand that
> short-circuiting exists to skip.
>
> Verified against the report's own table: every row now matches the impl.
>
> This is the **seventh** defect in this codebase caused by a `_` arm quietly
> absorbing a case that needed handling. The others: `set_result` (#46),
> `iris_select`, `json_stringify`, FFI argument packing (#33), `rust_call_*`,
> and `ProcessExit` as a terminator (#51).

### Original report

`impl Ord for V` defines `lt`/`le`/`gt`/`ge`. Calling the methods directly gives
the right answers; using the operators does not.

```iris
record V { x: i64 }
impl Ord for V {
    def lt(self, other: V) -> bool { return self.x < other.x }
    def le(self, other: V) -> bool { return self.x <= other.x }
    def gt(self, other: V) -> bool { return self.x > other.x }
    def ge(self, other: V) -> bool { return self.x >= other.x }
}
val a = V { x: 1 };  val b = V { x: 1 };  val c = V { x: 2 };
```

| expression | result | correct |
|---|---|---|
| `a < c` | **false** | true |
| `a <= b` | **false** | true |
| `a <= c` | **false** | true |
| `c >= a` | **false** | true |
| `a >= b` | true | true |
| `a.le(b)` | true | true |

The direct call is right, so the impl and the method dispatch are fine; the
operator forms are not reaching them. The answers are not uniformly `false`
either — `a >= b` is correct and `a < d` happens to be correct in
`tests/test_tier2.iris` — which suggests the operands are being compared some
other way rather than the impl simply being ignored.

`==` and `!=` **do** dispatch correctly to `impl Eq` in the same file, so this is
specific to the ordering operators.

This was invisible because `tests/test_tier2.iris` guarded each comparison with
`if !(a <= c) { println("FAIL: le"); return 1 }` and returned a code that
`--emit eval` discards (#53). The file printed "FAIL: le" on every run and
still exited 0. It is listed in `KNOWN_BROKEN` now that its checks are real.

Related: #26 records that tuples cannot be compared with `==` on either backend.

---

## 57. `map_entries` crashes the native backend — **FIXED**

> **Fixed** on 2026-08-17. Two mismatches against the same runtime signature,
> on both sides of the call.
>
> `iris_map_entries(IrisVal* map_val)` takes a **boxed** map and unboxes it
> internally; codegen passed the raw `IrisMap*`, so the unbox read a tag that
> was never written (`unbox_map type mismatch`). It also *returns* a boxed list,
> while the IR type is `list<...>` and every consumer (`list_len`, `list_get`)
> expects the raw `IrisList*` — so fixing only the argument moved the failure
> from a tag mismatch to an access violation.
>
> Both sides are now handled: the argument is boxed, the result unboxed.
> `map_entries` agrees across backends, and `tests/test_map_entries.iris` passes
> natively rather than only through the interpreter fallback.

### Original report

```iris
def main() -> i64 {
    val m = map();
    map_set(m, "a", 1);
    println(to_str(list_len(map_entries(m))));
    return 0
}
```

```text
runtime error (exit code 0xc0000409): iris: unbox_map type mismatch (tag=2078172688)
```

The program then completes only because `--emit eval` falls back to the
interpreter, where it is correct. `map_set`, `map_get`, `map_keys`,
`map_values`, `map_contains`, `map_len` and `map_remove` are all fine natively —
this is specific to `map_entries`, which returns a list of key/value pairs and
evidently unboxes the map with the wrong tag.

`tests/test_map_entries.iris` passes, including the assertions added for #4,
because the fallback hides it. Found while writing the map examples.

Prefer `map_keys` plus `map_get` when iterating a map in code that must run
natively.

---

## 58. The LSP server exits 1 when the editor closes stdin — **FIXED**

> **Fixed** on 2026-08-17 in `src/lsp.rs`. EOF on stdin now ends the session
> normally instead of propagating out of `run_lsp_server`.

The read loop used `read_exact(&mut byte)?`. When the client closed stdin, that
returned `UnexpectedEof`, `?` propagated it, and `main` did:

```rust
if let Err(e) = iris::lsp::run_lsp_server() {
    eprintln!("LSP server error: {}", e);
    process::exit(1);
}
```

```text
LSP server error: failed to fill whole buffer
```

`"exit" => break` was handled, so an orderly `shutdown` + `exit` was fine. But VS
Code closes the pipe on **window reload** and on **extension-host restart**
without always sending `exit` first, and a language client treats a non-zero exit
as a *crash*. After a handful of those in one window it stops restarting the
server and reports that it failed to start — which is what the symptom looks
like from the user's side, with nothing wrong with the binary or its path.

Measured, driving the server with a real initialize / didOpen / documentSymbol /
shutdown sequence and then closing stdin:

| | exit | stderr |
|---|---|---|
| before | 1 | `LSP server error: failed to fill whole buffer` |
| after | 0 | clean, all responses still returned |

A truncated body mid-message — a client that was killed — is handled the same
way, and also exited 1 before.

Also fixed while there: the header parser called `stdin.lock()` once **per
byte**, so it acquired a lock for every character of every header. It now locks
once for the life of the server.

**If the symptom returns, check the binary the extension is pointing at.**
`iris.executablePath` should be a stable copy (`~/.iris/bin/iris.exe`), never
`target/debug/iris.exe` — every `cargo build` relinks that file, and on Windows a
running server holds it locked, so the two fight. Refresh the stable copy after a
build; there is a VS Code task for it.

---

## 59. `iris lsp` rejected `--stdio`, so the VS Code server never started — **FIXED**

> **Fixed** on 2026-08-17. `lsp` and `dap` now accept `--stdio` and ignore it;
> stdio is the only transport either speaks.

`vscode-languageclient` appends `--stdio` to the server's argv whenever
`TransportKind.stdio` is configured, which the IRIS extension does. `Command::Lsp`
was a unit variant, so clap rejected the flag:

```text
error: unexpected argument '--stdio' found
Usage: iris.exe lsp
```

The server exited 1 the instant it was spawned, the client's first write failed
with `write EPIPE`, and after five attempts VS Code gave up:

```text
The IRIS Language Server server crashed 5 times in the last 3 minutes.
The server will not be restarted.
```

**Nothing about the binary, the path or `iris.executablePath` was wrong**, which
is what made this hard to see. `iris lsp` run by hand works perfectly; only
`iris lsp --stdio` — the exact command VS Code runs — failed. The client's
`EPIPE` names the symptom rather than the cause, and the usage error goes to the
server's stderr, which only surfaces in the extension's **Output → IRIS Language
Server** channel. That channel is the first place to look for this class of
failure, not the last.

Two diagnoses were made and discarded before this one: the LSP server's EOF
handling (a real defect, fixed as #58, but not this) and machine resource
pressure (wrong).

`dap` had the same missing flag and, once past it, the same EOF defect as #58;
both are fixed. `tests/lsp_dap_cli_transport.rs` runs all four invocations.

---

## 60. Method-call forms of builtins drift from the builtin itself — **FIXED**

Several builtins have two lowerings: `recv(ch)` and `ch.recv()`, `send(ch, v)`
and `ch.send(v)`, `list_pop(l)` and `l.pop()`. They are separate code paths, and
they have drifted.

**Fixed:** `ch.send(v)` did not record the channel's concrete element type the
way `send(ch, v)` does, so the matching `ch.recv()` fell back to the channel's
declared element type — `Infer` for an unannotated `channel()` — and left the
received value boxed. `assert(ch.recv() == 99)` then emitted

```text
%v153 = icmp eq ptr %v151, 99      ; invalid: ptr vs integer constant
```

while `assert(recv(ch) == 99)` was fine. Both forms now record and consult the
same map.

**Fixed:** `process.exit(1)` resolved through the module-qualified path, which
looked the name up in `fn_sigs` — where builtins also live — and emitted a
*generic* call, skipping the dispatch that turns `exit` into `ProcessExit`:

```text
%v38 = call i64 @exit(ptr 1)       ; against declare void @exit(i32)
```

That path now delegates to `lower_call`, so one implementation serves both.

**Fixed:** `l.pop()` was typed `option<_>` in `src/lower/mod.rs` (returning `IrType::Option(...)`) instead of `elem_ty`, while `list_pop(l)` and the runtime backend returned `elem_ty`. Method-call `l.pop()` now returns `elem_ty` matching `list_pop(l)`. `tests/test_methods.iris` directly asserts `assert(lst.pop() == 30)` using method syntax.

**Status:** FIXED.

---

## 61. Native `json_stringify` prints an f64 bit pattern — **FIXED**

> **Fixed** on 2026-08-20. The reported symptom was one case of a general
> defect: **no record could be stringified natively.** A record with `str` and
> `i64` fields returned the literal `"null"`, not just a wrong number.
>
> A record is emitted natively as a pointer to a flat LLVM struct
> (`%Point = type { double, double }`). That is not an `IrisVal*`, but
> `box_to_ptr` classified it under "not a scalar — already a ptr, no boxing
> needed" and passed it straight to a runtime function that walks *tagged*
> values. The walker read the first field's bytes as the tag: for
> `Point { x: 1.5, … }` that is `4612811918334230528`, the IEEE-754 pattern of
> 1.5 — which is why the symptom looked like a float on an integer path rather
> than a pointer on a value path.
>
> Records are now built into the shape the runtime actually expects: an
> `IrisList` of boxed field values tagged `IRIS_TAG_STRUCT`, via a new
> `iris_box_struct` helper. Fields are boxed by their own IR type, so a nested
> record recurses.
>
> Verified across all four shapes, native output identical to interpreted:
> `{"0":1.5,"1":2.5}`, `{"0":"hi","1":7}`, and nested
> `{"0":{"0":1.5,"1":2.5},"1":{"0":3,"1":true}}`. `test_json_auto.iris` is off
> `KNOWN_DIVERGENT`.
>
> **Limit at that time:** JSON keys were the positions of the fields, not their
> names. Since #311 (2026-12-25) they are the names, and this record gives
> `{"x":1.5,"y":2.5}`.

### Original report

```text
native: PASS: json_stringify(Point) = 4612811918334230528
interp: PASS: json_stringify(Point) = {"0":1.5,"1":2.5}
```

`4612811918334230528` is the IEEE-754 bit pattern of `1.5` read as an integer,
so a `double` is reaching an integer path somewhere in the native
`json_stringify` for a record. Found by the backend-agreement gate added for
#52; `tests/test_json_auto.iris` is listed in `KNOWN_DIVERGENT`.

---

## 62. `iris_codegen:` diagnostics were written to stdout — **FIXED**

> **Fixed** on 2026-08-17: all five emitters now use `eprintln!`.

The native build path printed progress and fallback notices —
`iris_codegen: using prebuilt runtime objects…`, `ld.lld link failed…` — to
**stdout**, mixed into the program's own output. Anything consuming that output
saw compiler chatter prepended to the program's results.

It hid a whole class of bug: the first backend-agreement sweep reported **all
122 corpus files as divergent**, because the native run's stdout began with a
codegen line the interpreter never emits. Real divergences were invisible behind
it. With the diagnostics on stderr the same sweep reported five, which was
actionable.

Diagnostics belong on stderr; stdout belongs to the program.

---

## 63. `for b in some_str` compiles but fails at runtime — **FIXED**

> **Fixed** on 2026-08-20. `for b in s` over a `str` iterates its bytes, which
> is what `tests/test_tier2.iris` expected: `sum_bytes("AB") == 131`.
>
> `lower_foreach` had one path and assumed it was a list — `ListLen` for the
> bound, `ListGet` for the element — so a string reached `list_len` and died at
> runtime. Both instructions have string counterparts already (`StrLen`,
> `StrIndex`, the latter documented as "byte value at position i"), so the fix
> is a branch on the iteratee's type, not a new primitive. No `bytes(s)` builtin
> is needed.
>
> The element type came from `match &iter_ty { IrType::List(inner) => …, _ =>
> IrType::Infer }` — the eighth instance in this codebase of a `_` arm quietly
> absorbing a case that needed handling, and it defaulted the byte to `i64` via
> the usual inference fallback. `str` is now handled and a **scalar iteratee is
> rejected at compile time** rather than emitting a `list_len` that cannot
> succeed:
>
> ```text
> error[E0103]: cannot iterate a value of type i64 -- `for` needs a list, a range or a str
> ```
>
> `Infer` deliberately stays on the list path: there the type is genuinely
> unknown, not known-bad.
>
> Verified on both backends: `sum_bytes("AB") == 131`, `sum_bytes("") == 0`, and
> a five-iteration count over `"hello"`. `test_tier2.iris` passes and is off
> `KNOWN_BROKEN`.

### Original report

```iris
def sum_bytes(s: str) -> i64 {
    var total = 0;
    for b in s { total = total + b }
    return total
}
```

```text
error[E0400]: [runtime error] type error — list_len: not a list
```

Iterating a `str` directly is accepted by the lowerer, which then treats the
string as a list and calls `list_len` on it. Either the loop should iterate the
string's bytes (which is what `tests/test_tier2.iris` expects — it calls this
"char/byte iteration" and asserts `sum_bytes("AB") == 131`, i.e. 65 + 66), or
the compiler should reject it and require an explicit conversion.

There is no `bytes(s)` builtin either, so there is currently no working way to
iterate a string's bytes.

Found after fixing #56 unblocked the earlier assertions in `test_tier2.iris`,
which now reaches this line. That file stays in `KNOWN_BROKEN` for this reason
rather than the comparison one.

---

## 66. Lambda lifting captures every variable in scope, including unused lists — **FIXED**

> **Fixed** on 2026-08-30. Lambda capture analysis now retains only outer
> identifiers referenced by the lambda body, in deterministic name order.

The old lowerer treated every scope entry as a free variable. In
`xs.map(|x: i64| x * 2)`, the lifted lambda captured `xs` even though its body
never mentioned it. Type inference then defaulted the unused capture parameter
to `i64`; native closure setup received the actual boxed list and aborted with:

```text
iris: unbox_i64 type mismatch (tag=6)
```

This was especially deceptive because `--emit eval` could fall back to the
interpreter after the native child crashed. Iterator map/filter/fold/any/all now
run natively without that abort, a closure that genuinely references
`multiplier` still captures it, and an IR regression test asserts that the
unused receiver produces an empty capture list.

---

## 67. `list<Record>` corrupts the ORC host heap — **FIXED**

Native records are pointers to flat LLVM structs, but `ListPush` previously
stored that raw pointer where the runtime requires a tagged `IrisVal*`.
Releasing the list interpreted the record's first bytes as an `IrisTag`. A
standalone executable happened to avoid a dangerous tag value; ORC address
layout made the same code exit with `STATUS_HEAP_CORRUPTION`.

Records entering type-erased storage are now wrapped as
`IRIS_TAG_NATIVE_OBJECT` and recovered with `iris_unbox_native_object`. The
runtime tracks the flat object with its own RC kind, distinct from the
reflection/JSON `IRIS_TAG_STRUCT` field-list representation.

The fix also closes a Windows allocator boundary: generated code no longer
resolves arbitrary process `malloc`/`free` symbols. It calls
`iris_alloc_bytes`/`iris_free_bytes`, ensuring JIT allocation and runtime release
use the same CRT heap. `tests/orc_ais_v2.rs` is the reduced regression.

---

## 68. FFI calls above six arguments silently drop arguments — **FIXED**

Both runtime and interpreter dispatchers used a six-argument function pointer
for every larger call. ROS 2 QoS creation needs seven arguments, Twist publish
needs seven and Pose publish needs eight, so foreign code read missing arguments
as stack garbage and could throw across the Rust boundary.

Both backends now dispatch exact integer arities through 12 and return failure
above that limit. `std.ffi` exposes asserted seven/eight-argument wrappers; the
known-answer fixture weights every argument so truncation or reordering cannot
pass. The live Humble QoS/Vector3/Twist/Pose roundtrip passes in native and
interpreter modes.

---

## 69. Large MinGW JIT functions cannot resolve `___chkstk_ms` — **FIXED**

LLVM emits the MinGW stack-probe helper for a Windows x86-64 function whose
frame crosses a page. A normal linker obtains it from compiler-rt/libgcc, but an
ORC object load has no archive-link phase. Complex ROS 2 code therefore failed
materialization even though smaller JIT functions worked.

The linked runtime now contains the canonical x86-64 Windows probe (preserving
RAX/RCX and probing without changing RSP), and ORC registers it under the MinGW
external symbol. The ROS 2 v2 semantic contract exercises this path and now
passes in process.

---

## 70. LLVM 17 AVR miscompiles i64 loop PHIs and crashes on the O0 array-loop selector — **GUARDED**

The allocation-free control-loop fixture exposed two LLVM 17 AVR backend
failures on `atmega328p`: direct O0 instruction selection access-violates in
the AVR DAG selector, while the O1 pipeline emits an infinite loop after
dropping the i64 induction update.

IRIS now fails closed for the `arduino-uno` preset: cyclic CFGs and fixed arrays
are rejected before LLVM code generation with an explicit diagnostic. The
physically validated Uno subset includes scalar stack values, direct calls,
branches, checked arithmetic and bounded board hooks. Cortex-M and ESP32-C3
retain loop/fixed-array support. This issue remains guarded rather than fixed
until a newer LLVM AVR backend or a dedicated AVR lowering path passes the same
hardware test.

---

## 71. A native closure capturing a record reads the wrapper as record data — **FIXED**

Native record captures are wrapped with `iris_box_native_object` before they
enter a closure environment. Lambda entry lowering handled scalar and container
captures but did not apply the matching `iris_unbox_native_object` operation for
records. Field access therefore performed a GEP on the tagged `IrisVal` wrapper,
producing address-dependent integers instead of the record's fields.

Record capture extraction now uses the same type-directed unboxing helper as
spawn trampolines. The reduced record/closure integration case passes repeatedly,
the adjacent closure/channel/spawn suites pass, and the full all-target suite
passes with the fix.

---

## 72. Async tasks: what the state-machine design does not cover — **OPEN (by design)**

`async def` bodies are compiled into state machines (`src/pass/async_lower.rs`)
run by a per-thread cooperative executor. The boundaries:

- **A task belongs to the thread that created it.** A `spawn` or `par for`
  worker cannot capture a task directly or through a visible container such
  as an array (E0373). Create and await the task on the same thread and send
  its result over a channel. See `nested` in [the async tests](../tests/test_async_tasks.iris).
  The check uses the capture type. It cannot see a task hidden inside an
  opaque closure environment or a trait object. Task migration remains unsupported.
- **Tasks run while their thread waits** -- on `await`, or on a blocking
  `recv`. A program that creates a task and never waits on anything does not
  run it.
- **A `&mut` argument** cannot be given to an `async def` (E0373): the task may run
  after the variable is gone.
- **A task that never runs**, because nothing awaits it, stays until the program
  ends, about 200 bytes and what it was given. Tasks kept in a list or a record are
  freed with it.
- **Awaiting a channel nothing will ever send to waits forever**, like a blocking
  `recv`; the executor sleeps while it waits.
- **`http_send_async` speaks `http://` only.** Use the `tls_*` functions of `std.net`
  for HTTPS. Accepting, connecting, reading and writing on sockets can be awaited, and
  a `send` wakes such a wait at once.

Checked on 2026-12-26 on both backends, and no longer limits: a fixed-size array after
an `await`, and the memory of values made in a loop.

## 73. Program state: what it does not do yet — **OPEN (by design)**

`var` at the top level (program state) is new; its boundaries:

- **No lock, and no unsafe use** (since 2026-12-26, #328). State that one thread
  changes while another may use it is E0108. An `atomic`, a `mutex` and a
  channel may be used from everywhere. Two threads that only store a number, as
  in `stop = true`, are accepted.
- **State is per program, not per brought module.** A brought module's `var`
  declarations merge into the program by name; two with the same name are a
  compile error.
- **Handoff types.** Evolution carries state of nearly every type from one
  generation to the next (since 2026-12-27): numbers, text, lists, maps,
  options, results, tuples, fixed arrays of up to 256 elements, records and
  choices, generic and recursive ones too, and what an `atomic` or a `mutex`
  holds. Not carried: a function, a `dyn`, a channel, a task, a tensor, and a
  record that has `Drop`, because what those hold cannot be written down. Such a
  variable is re-initialised in the new generation, and the promotion says so;
  a manifest `state` contract (snapshot/import functions) carries it by hand. A
  version in which such a type is made of something else, as when a variant
  holds another type, is refused.
- **Microcontrollers keep scalar state only.** `iris embedded` accepts `var`s
  of type `i64`, `f64` and `bool` (globals in `.bss`, initialised on the
  entry's first call); any other type is rejected because it needs the heap.
- **The interpreter keys state by module.** A host that interprets the same
  `IrModule` twice should call `iris::interp::init_program_state` (or
  `reset_program_state`) between runs; `iris evolve` does this for every
  scenario.

## 74. ROS 2: what the rclcpp bridge does not cover yet — **OPEN**

`std.ros2` runs on rclcpp, rclcpp_action, rclcpp_lifecycle and tf2_ros
(verified on Windows Humble with Cyclone DDS; see
[ros2-build.md](ros2-build.md)). Its boundaries:

- **macOS is unbuilt.** Linux was built and verified on 2026-10-20 (ROS 2
  Humble, Ubuntu 22.04, Fast DDS: `tests/ros2_live.rs` native and ORC, and
  all 16 interop checks, via `tools/ros2/linux_check.sh`). The macOS paths of
  the CMake project and the `dladdr` install discovery have not been compiled
  or run. On Windows only Cyclone DDS was exercised: `rmw_fastrtps_cpp.dll`
  does not load on the validation machine.
- **A context is served by the program unless told otherwise.** Then a long
  calculation between two `spin_once` calls delays what arrives. Since
  2026-12-27 `context_serve` gives the context a thread of its own, several
  threads can take its events, and `group_create` makes sure that the events of
  some sources are handled one at a time. That is one thread for each context:
  it only takes messages in, and does not wait for the program's work.
- **Decisions are policies, not callbacks.** IRIS code cannot run inside an
  rclcpp callback, so goal acceptance, cancel acceptance, lifecycle callback
  results and parameter validation are configured in advance
  (`action_server_create_with`, `lifecycle_set_result`, parameter
  descriptors). A program cannot, say, accept a goal by inspecting it.
- **QoS** of topics is complete since 2026-12-27: history, depth, reliability,
  durability, deadline, lifespan and liveliness, with `EVENT_QOS` for what the
  middleware reports. Services and actions keep the defaults of ROS 2.
- **Per-call cost** is unmeasured: each `std.ros2` call opens the bridge
  (an OS-cached load) and resolves its symbol.

## 75. A user function named like a C library symbol breaks native linking — **FIXED**

A native executable emitted user functions under their source names, in the
same symbol namespace as the C runtime and the libraries it links. A program
defining `def send(...)` failed to link on Windows (`duplicate symbol: send`,
against Winsock's import library); against a shared C library the same
definition would instead have replaced `send` for the runtime's own TCP code.
`log`, `free`, `connect`, `exit` and the like were exposed in the same way.
Found building `projects/self_upgrading_service/client.iris` natively.

Native executables (`iris build`, `--emit binary`, native `--emit eval`, `-g`
builds) now name every user function `iris.<name>`. `.` cannot occur in an
IRIS or C identifier, so the name collides with nothing. Compiler-internal
`__` functions and the C `main` wrapper keep their names, debug info still
shows the source name, and ORC/JIT, `--emit llvm` and embedded output are
unchanged. Covered by `tests/native_symbol_namespace.rs` (`send`, `connect`,
`free`, called directly and through a function value).

## 76. `iris evolve-serve`: what the service host does not do — **OPEN (by design)**

Checked against the source on 2026-12-26. A gateway that panics, calls one at a time,
rollback by hand only, and HTTP without TLS were limits of the first version. The
service now catches traps and rolls back by itself, runs gateways marked `parallel`
together, and serves HTTP/1.1 and HTTP/2 with TLS, client certificates and signed
upgrades: see [governed evolution](governed-evolution.md) and its tests. What is left:

- **The gateways are fixed at start.** An upgrade keeps the manifest's gateways and
  ABIs; it cannot add an endpoint.
- **An upgrade must do better** on at least one scenario step. `--min-improved-steps 0`
  accepts one that does as well, such as a rewrite (since 2026-12-26).
- **Rollback keeps one direction of state.** A variable that only the newer version
  had is lost, and starts afresh if that version is promoted again.
- **State that is carried over** is a number, a `bool`, text, a list of those, or a
  record of numbers and `bool`s. For another type write a state contract (#73).

## 77. Embedded objects referenced the hosted runtime's abort — **FIXED**

Since 2026-09-12 every `extern` function has had a weak fallback definition
that calls `iris_unhandled_effect_abort` when nothing else defines it. On a
microcontroller the board support package defines the hooks, but the
fallback's body stays in the module's `.text` and keeps its reference, and
the embedded runtime does not define that symbol. Linking a firmware would
have failed with an undefined reference, including for
`examples/embedded/uno_button_led.iris` (its hardware report is from
2026-08-31, before the change). Found by listing the symbols of the
`projects/uno_controls` objects.

Bare-metal targets (`avr-*` and `*-none-*` triples) now declare `extern`
functions without a fallback. The modules' only undefined symbols are the
board hooks they call, libgcc's 64-bit arithmetic helpers, and avr-libc's
`__do_clear_bss`/`__do_copy_data`. Covered by
`uno_programs_keep_scalar_state_between_steps` in
`tests/embedded_allocation_free.rs`. Not re-verified by a link: no AVR-GCC
on the machine that found it.

## 78. Global constants were lowered in hash order — **FIXED**

Each function materialised every global `const` at entry by iterating a
`HashMap`, so two compilations of the same source produced IR with the
constants in different orders. Execution was unaffected (constants are
inlined), but the embedded proof fingerprint is a hash of the IR, so a
rebuild of the same firmware could get a different fingerprint, and a board
report could not be checked against a rebuilt manifest. A program with two constants produced one of two
fingerprints on alternate builds. Constants are now lowered in name order.

## 79. Native arrays of heap values were empty — **FIXED**

`AllocArray` for a non-scalar element type (`[str; N]`, arrays of records)
was emitted as an empty runtime list, and its initial elements were never
stored. Every native load from such an array failed its bounds check
(`list index 1 out of bounds (len=0)`), while the interpreter was right.
Found in `projects/cli_tools/csvkit.iris`, whose condition parser walks an
array of operator strings. The backend now boxes and pushes each initial
element. Covered by `tests/native_heap_arrays.rs`.

## 80. Strings from `split` were freed while a record field still held them — **FIXED**

`iris_str_split` and `iris_str_chars` put freshly allocated strings in boxes
without a reference count, unlike `iris_box_str`. A record that stored one of
those strings retained it, and the retain created the string's first count.
When the split list was released, each box released its string as if it
owned a count, which took the record's count to zero and freed the string. A
later allocation reused the memory: natively, `parse_log_line` in
`projects/cli_tools/logs.iris` returned a `path` of `"0"`, and a loop doing
this corrupted the heap at exit (`c0000374`). Whether it showed depended on
allocator reuse, so simpler tests passed by luck.

Boxes made by those functions now hold one counted reference to their string
(`box_owned_str`), as `iris_box_str` does. A side effect is that their strings
are now freed with the list, where before they leaked. The native and
interpreter `.iris` corpus and the catalog were re-run afterwards. Covered by
`tests/cli_tools.rs`, whose log analysis failed natively before the fix.

## 81. `std.ais` `active_inference_step` chose action 0 whatever the model — **FIXED**

The function updated beliefs and then "chose" an action by expected free
energy, but the loop over actions computed the same number for every one: it
read neither the transition model nor any preferences, and
`qs * 0.0 - log(qs)` parsed as `(qs * 0.0) - log(qs)`. The first action
always won. Nothing in the repository called it, so no result depended on it.
It did, however, back the description of `std.ais` as including active
inference. Found while building `projects/gridworld_inference`.

`GenerativeModel` now documents its tables' layout (log-probabilities;
transitions at `(a * n_states + s) * n_states + s'`).
`model_expected_free_energy(gm, beliefs, action, log_preferences)` computes
the one-step expected free energy, risk (KL divergence of predicted
observations from preferred ones) plus ambiguity.
`active_inference_choose` takes the minimum, and `active_inference_step`
uses it with uniform preferences. Checked against hand-computed values (KL
2.303 versus 0.105) in `tests/test_ais_active_inference.iris`, on both
backends.

Still not covered: multi-step policies, learning of the model's tables, and
the epistemic value of parameters. The policy-level `expected_free_energy` /
`active_inference_select` pair measures risk as a squared distance between
distributions, not a KL divergence, and takes ambiguity and epistemic value
from the caller. `projects/gridworld_inference` implements multi-step
planning and Dirichlet learning in the project itself.

## 82. Loop-invariant code motion hoisted guarded divisions and indexing — **FIXED**

LICM moved every invariant, side-effect-free instruction out of a loop,
from any block, including blocks that run only under a condition. A guarded
`if len(s) > 0 { a % len(s) } else { 0 }` inside a loop therefore divided by
zero when `s` was empty (the interpreter stopped; natively it is undefined
behaviour, a hardware fault on x86). Guarded `str_index` and `slice` went the
same way. Its list of safe instructions also included `DynCall` (a dynamic
method call can do anything) and `split` (a fresh mutable list each time).
Found by the differential tester (`tests/differential.rs`, seed 3).

An instruction that can fail (integer division or remainder by anything
but a non-zero constant, `str_index`, `slice`, `repeat`, variant-field
extraction, tensor operations) now moves only from the loop header, which
runs on every entry to the loop. `DynCall` and `split` stay where they are.

## 83. A parameter named like an LLVM temporary broke native compilation — **FIXED**

The LLVM backend named parameters `%<name>`. SSA values are `%v<id>` and
temporaries have names like `%box0`, so a parameter or captured variable
called `v3` produced "multiple definition of local value named 'v3'" and the
native build failed. Parameters are now `%p.<name>` (`.` cannot occur in an
IRIS identifier). Found by the differential tester (seed 3: a closure
capturing `v3`).

## 84. The backends printed floats differently — **FIXED**

Natively `to_str` and `println` used `%g`: six significant digits and an
exponent (`0.333333`, `1.23457e+08`, `nan`). The interpreter printed the
shortest round-trip form (`0.3333333333333333`, `123456789.125`, `NaN`).
Native output lost precision, and the corpus avoided printing floats.
Both now print the fewest significant digits that read back as the same
value, without an exponent, by the same steps (`iris_format_float` and
`interp::format_float`), and JSON output uses the same form.

## 85. Map iteration order differed between backends and between runs — **FIXED**

The interpreter kept maps in a randomly seeded `HashMap`, so `map_keys` came
back in a different order on every run; natively the order was the hash
buckets'. Map iteration (`map_keys`, `map_values`, entries, JSON output) is
now in key order (bytewise) on both backends.

## 86. A closure over a fixed array corrupted the native heap — **FIXED**

`val a = [10, 20, 30]; val f = |z: i64| z + a[0]; f(1)` exited with
0xC0000374 (heap corruption) natively and ran correctly interpreted. A
fixed array of scalars lives on the stack, and its raw address went into
the closure's capture list, where the runtime expects a boxed value; freeing
the closure `free()`d the stack. Arrays of strings or records (runtime
lists) went in unboxed the same way. The same path serves list elements and
spawn environments. Found by the differential tester: seeds 33, 59, 67, 110,
132, 185 and 187 all reduced to it.

A fixed array put in a generic slot is now copied: scalar elements into a
heap block the box owns (`iris_box_scalar_array`), other elements into a new
list (`iris_box_array_list`). Arrays are values, so the copy is also the
interpreter's semantics: a store to the array after the closure was made is
not seen by the closure, on either backend.

## 87. A closure did not capture a name used only inside an index — **FIXED**

`val f = |z: i64| z + a[v % 3]` failed to compile on both backends with
"cannot find 'v'". The free-variable search (`expr_uses_name`) looked at an
index expression's base and not at its indices. It also skipped named call
arguments, a `for` loop's `step`, and effect-handler arm bodies. Found by
the differential tester (seeds 37, 148, 152, 157, 194).

## 88. A closure calling another closure failed type inference — **FIXED**

```iris
val p0 = "abc";
val h = |z: i64| z + len(p0);
val k = |z: i64| h(z) * 2;
```

failed with "type mismatch: i64 vs str -- CallClosure arg %4 param 0". A
closure's type lists its captures before its parameters, and a call
supplies only the parameters. Inference skipped the captures by counting
them at the `make_closure` in the same function, so a closure reached
through a capture or a parameter (none there) had its captures checked
against the call's arguments. The arguments are now matched to the trailing
parameters. Found by the differential tester (seeds 22, 27).

## 89. A function could fall off its end without a value — **FIXED**

`def f() -> i64 { }` compiled. If `f` was never called, a binary was built;
if it was called, the build failed after inlining with an internal "operand
not defined" message. A function whose declared result carries a value
(scalars, `str`, collections, `option`, `result`, arrays, non-empty tuples
and records) is now rejected when control can reach the end of its body
without one:

> function 'f' declares `-> i64` but can reach the end of its body without a
> value — end the body with an expression or a `return`

A body that ends in `panic`, a `while true` or `loop` left only by
`return`, or an `if`/`when` whose every arm returns is accepted. `-> unit`
needs no value. None of the 417 `.iris` files in the repository relied on
falling off. Found while reducing a differential-tester program.

## 90. A tag-only variant of a payload-carrying enum broke native builds — **FIXED**

```iris
choice Shape { Dot, Circle(i64), Label(str) }
val sh = Shape.Dot;
when sh { Shape.Dot => 1, Shape.Circle(r) => r, Shape.Label(l) => len(l) }
```

failed natively with "'%v0' defined with type 'i64' but expected 'ptr'" and
ran interpreted. A variant without a payload is an immediate tag, and the
`when` extracts payload fields in each payload arm; the extraction passed
the tag where the runtime takes a pointer. The runtime already accepts a tag
cast to a pointer (it is how such values travel through record fields and
parameters), so the tag is now cast. Found by the differential tester when
it began generating enums with payloads: 32 of seeds 1–40 failed on it.

## 91. A binding's annotation did not complete its initialiser's type — **FIXED**

`val o: option<i64> = none()` bound `o` as an `option` of undetermined
element type: the annotation shaped `list()` and `if` branches but was not
the binding's type. Inference usually recovered the element from later
uses, but not where only lowering could see it, so
`((when o { some(x) => x, none => 3 }), "hi")` was rejected on both backends
with E0207 "type annotations needed". When the initialiser's type leaves
parts open and the annotation fills them, the annotation is now the
binding's type. Found by the differential tester (seeds 15, 32).

## 92. Strength reduction rewrote a float `x - x` to an integer zero — **FIXED**

The pass replaced `x - x` with `0` for every type. For floats that is wrong
(`x - x` is NaN when `x` is NaN or infinite), and the zero was an integer
constant typed `f64`, which the LLVM backend wrote as `double 0` and clang
rejected. The pass now rewrites integers only. Found by the differential
tester (seed 22, `fclip(fl19 - fl19)`).

## 93. The interpreter stored string map keys with quotes — **FIXED**

The interpreter turned a key into text by displaying it, and a displayed
string is quoted, so `map_set(m, "ab", 1)` stored the key `"ab"` with its
quotes. Lookups agreed with themselves, but `map_keys` returned the quotes
(`join(map_keys(m), ",")` was `"ab","x"` interpreted and `ab,x` natively),
and a map whose keys came from elsewhere, such as the interpreter's
`json_parse` builtin, could not be read with `map_get`. A string key is now its own text, as natively. Found by
the differential tester (16 of seeds 1–40 printed map keys).

## 94. `std.unicode` miscounted UTF-8 and misnamed categories — **FIXED**

`is_continuation` returned true for every byte from 0x80, but only
0x80–0xBF continue a sequence; 0xC0 and above begin one. So lead bytes were
skipped: `codepoint_count("héllo")` was 4 and `codepoint_count("日本語")` 0.
`category` reported Latin-1 letters as `Lo` (À is `Lu`, é and ß are `Ll`)
and newline and tab as `Zs` (they are `Cc`). Found by the first reference
test for the module (`tests/test_unicode_reference.iris`), written under the
new rule that every stdlib function is tested against an independent
reference. `category` still knows only ASCII, Latin-1, the C0/C1 controls
and the digits `is_digit` accepts, and says `Cn` for everything else.

## 95. Native servers on Windows could share a port with another server — **FIXED**

The native runtime set `SO_REUSEADDR` on listening sockets. On Unix that
only lets a restarted server reuse a port still in TIME_WAIT; on Windows it
lets a second socket bind a port that is already listening, and the two then
split its connections. Two copies of a native server on one port both
started, and each received some of the other's clients; the interpreter
(Rust's `TcpListener`) correctly failed the second listen, so the backends
disagreed. Found when the corpus ran `tests/test_async_sockets.iris` twice at
once. Windows now uses `SO_EXCLUSIVEADDRUSE`: a busy port fails to listen on
both backends, and the test picks the first free port.

## 96. `--emit eval` hid native failures behind the interpreter — **FIXED**

When the native build or run failed, `--emit eval` printed a note and ran the
program again in the interpreter; if the interpreter got it right, the run
passed. The corpus test compared "native" output that was in fact the
interpreter's with the interpreter's own, so four native-only defects (#97 to
#100) passed for as long as they existed. Eval now reports the native failure
(E0302, with the program's own output first) and falls back only when there is
no native toolchain at all, saying so; `IRIS_INTERP_FALLBACK=1` restores the old
retry.

## 97. Native `list_insert` was an access violation — **FIXED**

`iris_list_insert` stores a boxed `IrisVal*`, as `push` does; codegen passed the
raw scalar, which the runtime dereferenced. Every native `list_insert` crashed.
The value is now boxed by its type.

## 98. Native `gc_stats()` returned an empty map — **FIXED**

`iris_gc_stats_map` returned a boxed map, but generated code holds a
`map<K, V>` as a raw `IrisMap*`, so `map_len(gc_stats())` read the box as a map
and answered 0. It returns the map itself.

## 99. An `extern def` of a C library function aborted — **FIXED**

Every extern got a weak definition that aborts with "no handler for effect",
so an extern used only as an effect operation still links. But a weak
definition in the program's own object stops the linker looking in libraries:
`extern def fabs(x: f64) -> f64` called the stub, never the C library. The
stub is now emitted only for externs some `handle` block names; any other
extern is declared, so the real function links, or the linker names it as
missing.

## 100. Heap corruption after `list_slice`, `list_concat` and other list copies — **FIXED**

`push` of an integer or float stores the value inside an arena of chunks
owned by the list. Copying a list (`list_slice`, `list_concat`, set
operations, reversals) pushed pointers *into that arena* into the new list and
retained them, which made them look separately owned: releasing the copy freed
addresses in the middle of the original's arena (0xC0000374), and a copy that
outlived its source read freed memory. Recursive choice payloads were also
typed as empty records (`choice Nat { Zero, Succ(Nat) }`), so native code
unboxed them as records.

A scalar that lives in another list's arena is now copied into the new list's
own arena; a boxed value is freed only if it was allocated on its own; a list
releases its owned elements even when it also has an arena (they used to
leak); and enum payloads resolve to the enum. Separately, freeing every live
object at exit is now opt-in (`IRIS_FREE_AT_EXIT=1`): the memory goes back to
the system anyway, and objects shared by two structures were freed twice.

## 101. Native code did not check list indices — **FIXED**

The interpreter rejected `list_get(xs, 5)` on a three-element list; the
native binary read past the end, or crashed with an access violation, from
the inline list access codegen emits for `i64` and `f64` lists. Every index is
now checked on both backends (one compare, inlined), and an out-of-range or
negative index stops the program with E0403 and the index and the length.

## 102. Native integer division by zero gave an arbitrary answer — **FIXED**

`a / b` with `b == 0` was an LLVM `sdiv`, which is undefined behaviour: a
constant divisor of zero was folded to whatever LLVM chose, and a run-time one
crashed. Both backends now stop with E0402. `i64::MIN / -1` is an overflow
(E0409) on both; `i64::MIN % -1` is 0.

## 103. Integer overflow wrapped silently in native code — **FIXED**

The interpreter stopped on `9223372036854775807 + 1`; native code wrapped to
`-9223372036854775808`, so the two backends disagreed and the native answer
was wrong without a word. Three more paths wrapped on both backends: strength
reduction rewrote `x * 2^n` as a shift, and the compile-time evaluators
(`const def` calls and constant expressions) used wrapping arithmetic, so
`BIG * 2` printed a negative number. Integer `+`, `-`, `*` and `/` are now
checked everywhere and stop with E0409, naming the operation and operands;
the shift rewrite is gone (LLVM does it itself where it is sound). Where
wrap-around is the intent -- hashes, random-number generators -- use
`wrapping_add`, `wrapping_sub` and `wrapping_mul`. The cost, measured on a
native benchmark of 60M calls, 20M floating-point steps and 20M list reads,
is about 2%.

## 104. Infinite recursion in a pure function could be miscompiled — **FIXED**

Pure functions were declared `willreturn`, which tells LLVM the call always
returns. A pure function that recursed forever let LLVM delete or rewrite the
recursion, producing a trap or a wrong answer instead of a stack overflow.
`willreturn` is no longer emitted.

## 105. A stack overflow ended the native program without a word — **FIXED**

Deep or endless recursion killed a native program with 0xC00000FD on Windows
(SIGSEGV elsewhere) and no message; the interpreter reported "not yet
supported -- call depth exceeded". Both now report E0408, "stack overflow: the
recursion is too deep, or never ends", at the call that recursed: natively
from a guarded exception handler (Windows) or an alternate-stack signal
handler (POSIX) that keeps the output printed so far. On POSIX a fault outside
the stack is reported as an invalid memory access (E0400) rather than blamed
on recursion.

## 106. A boxed `bool` could read back as `true` natively — **FIXED**

Generated code declared the runtime's `iris_box_bool(int)` as taking an LLVM
`i1`. An `i1` argument defines only the register's low bit -- on Windows x64
at most the low 8, even marked `zeroext` -- and the C side read all 32, so
whatever the register held before made `false` read as `true`. Any `bool` in
a tuple, list, option or record field could flip: `(correct, rewarded,
first)` returned from a function read back as `(true, true, ...)` in a T-maze
test while the interpreter was right; the machine code set `%al` with `sete`
over a register holding an address. The value is now widened to an `i32`
before the call, which every target's ABI passes whole.

## 107. Native `mkdir` and `remove_file` reported the opposite of what happened — **FIXED**

Both returned 0 on success and -1 on failure from C, but were declared to
return a `bool`; the low bit of 0 is false, so a successful `mkdir` returned
`false` and a failed one `true`. They return 1 and 0, as the interpreter's
do, and `mkdir` creates missing parent directories as the interpreter's
`create_dir_all` does.

## 108. An error in a brought file was reported in the main file — **FIXED**

Spans restarted at 0 in every file, and diagnostics were rendered against the
main file's text: `x * fatcor` in `helper.iris` was reported as
`main.iris:2:20`, underlining `def main() -> i64 {`. Every compile now gives
each file its own span range (the main file first, unchanged), and a
diagnostic in a brought file is rendered in that file, in the terminal, in
`--error-format json` and in the editor (at the `bring` that names the file,
with the file's own position in the message). Native runtime errors carry the
file too.

## 109. Runtime errors could name the wrong line — **FIXED**

The position of a failing instruction came from a table keyed by its index in
its block, and no pass maintained it: once constant folding deleted an
instruction, every later position in the block shifted, and a division by
zero was reported on the line before it. The interpreter also wrapped an
error again in every frame on the way out, so the outermost call won: an
index error two calls deep was reported at `return 0` in `main`. Positions are
now keyed by the value an instruction produces (and restored across the
passes for the rest), both backends use the same rule -- the innermost frame
in the user's files, the expression that failed -- and inlining carries
positions into the caller.

## 110. A nested `list(...)` literal was rejected, and its first element ran twice — **FIXED**

`val g: list<list<f64>> = list(list(0.8, 0.1), list(0.1, 0.8))` failed with a
type error (with no position): the inner `list(...)` saw the outer annotation
and typed itself `list<list<f64>>`. And the first element was lowered twice --
once to infer the element type -- so `list(f(), g())` called `f` twice. Each
element is now lowered once, against the element type.

## 111. The interpreter dropped a program's output when it failed — **FIXED**

`--emit eval` in the interpreter captures what the program prints and returned
it with the result -- and discarded it with an error, so a program that
printed and then failed an `assert` showed only the error. Native runs kept
the output. Both do now.

## 112. Freeing a long integer list took a lock per element — **FIXED**

Dropping a list looked each element up in the reference-count table, taking
and releasing a mutex per element: 60 ms for two million integers, which made
a push-heavy benchmark 60% slower than before the list-ownership fix (#100).
The scan takes the lock once.

## 113. Parallel native builds in one process could hang — **FIXED**

Each in-process native build initialised the LLVM target, which registers it
in LLVM's global target list. Two threads doing so at once could link the list
into a cycle, and every later target lookup looped forever -- the test suite
hung in `tests/module_system.rs`. Initialisation now happens once per library,
under a lock. The prebuilt-runtime cache's temporary files are also unique per
thread, not only per process.

## 114. `std.ais`: `epsilon_greedy` never explored the last action — **FIXED**

It drew the exploratory action with `random_range(0, n - 1)`, but the range is
half-open: the last action was never explored, and with two actions none was.
Homeostat health also averaged raw deviations, so a variable measured in
milliseconds swamped one measured as a fraction, and a system inside every
band read as unhealthy; deviations are now measured in tolerances.

## 115. A keyword used as a name gave a cascade of errors — **FIXED**

`val choice = ...` reported "expected identifier, but found 'choice'" and then
an error for every later use, several of them at unrelated tokens after the
parser lost its place. A noun-like keyword (`choice`, `type`, `trait`,
`impl`, `match`, `const`, `extern`) in a name's place is now one error per
use -- "`choice` is a keyword, so it cannot be used as a name" -- with a fix
(`choice_`), and the parser carries on as if it were the name.

## 116. A binding's annotation could be ignored — **FIXED**

`val z: i32 = a`, with `a` an `i64`, compiled, and `z` was an `i64`:
printing it after `val a = 3000000000` showed `3000000000`. `val x: f64 = 1`
compiled too, and `x` stayed an integer, so the error appeared later, at the
first use with a float (`x * 0.5`). Nothing checked an annotation against its
initialiser. The source type checker (src/lower/typeck.rs, which types the
program before lowering) now reports both at the binding, with a fix: `a to
i32`, `1.0`.

## 117. An integer passed for a float parameter crashed natively — **FIXED**

`def f(x: f64)` called as `f(3)` passed the integer through unconverted: the
native build failed with invalid LLVM IR (`mul i64 3, 2.5`), and the
interpreter with a run-time type error inside `f`. It is now a compile error
at the argument, pointing at the parameter, with the fix `f(3.0)`.

## 118. Types the program declared did not reach the values it built — **FIXED**

Lowering gave a value's unknown parts an `i64` default where the program
said otherwise: an unannotated `map()` was `map<str, i64>` whatever it held
(storing `2.5` read back an integer); `ok(7)` under `result<i64, str>`
carried an `i64` error type; an empty `list()` passed for a `list<f64>` or
assigned to a `list<str>` variable became `list<i64>`; a literal annotated
`u8` or `i32` stayed `i64`. Lowering now takes these types from the source
type checker. `tests/test_expected_types.iris` covers each, on both
backends.

## 119. Native `to_str` of a `u8`, `i8` or `u32` failed to build — **FIXED**

The narrow integer types had no case in native `to_str` and fell through to
the boxed converter, which was handed the raw value: `to_str(65 to u8)` was
invalid LLVM IR. They are widened to `i64` first.

## 120. Native tensor indexing read the wrong memory, or returned NULL — **FIXED**

`t[i]` read the runtime's `IrisTensor` header as if it were the data (a
2x2 tensor's `t[1]` was 8.66e-43), `t[i, j]` called a stub that returned
NULL, and the interpreter treated one index as the first coordinate
(`t[1]` on 2x2 gave row 1, column 0) and a tensor written inside a called
function or a `par for` body lost the write. Both backends now read
`t[i, j, ...]` (every dimension) or `t[k]` (the flat row-major position),
any rank, through the runtime (`iris_tensor_get_at` / `iris_tensor_set_at`);
another count of indices, or an index out of range, is E0403 naming the
dimension. Interpreter tensors share their storage, as native ones do.
`tests/test_tensor_indexing.iris` (rank 2, 3 and 5, reads and writes, both
backends), `tests/runtime_errors/tensor_index_*.iris`.

## 121. `--emit simd` produced IR that LLVM rejected — **FIXED**

Every loop's back-edge was given `!llvm.loop !llvm.loop.vec.f64`, which is
not valid (an attachment names a metadata node), so `--emit simd` output
failed to parse for any program with a loop; the explicit vector kernels
had unseparated operands, undefined values, `floor` emitted as `fneg`, `f32`
vectors calling `sqrt.v8f64`, and nothing ever called them; the target
features enabled AVX-512 on an x86-64-v3 (AVX2) target. Now: `--simd` (and
`--emit simd`) gives each element-wise `par for` body a `<VF x T>` kernel
that the loop runs through `iris_par_for_chunked` (one contiguous range per
thread), with every check the scalar body makes done per vector before any
store, and an iteration that would fail run by the scalar body; other loops
get a width hint on their own `distinct` loop node. **Tested:**
`tests/simd_kernels.rs` builds and runs `test_simd_kernels.iris` (five
kernels, every element checked bit for bit against a sequential loop) and
holds an overflow and an out-of-range index inside a vectorised loop to the
scalar build's exact report. A 4M-element `f32` loop ran in 52 ms against
1950 ms scalar on this machine. **Limits:** only bodies that read and write
tensors at the loop index and compute on numbers are vectorised; the rest
run as before.

## 122. The backends disagreed on several scalar operations — **FIXED**

Found while making the vector kernels match the scalar code: natively,
`pow`, `min`, `max` and `sign` of an `f32` failed to build (they named `f64`
intrinsics); `x != x` for NaN was `false` (`fcmp one`); a shift by the
width or more was poison; the IR's `floordiv` (no source syntax; IR built
by tools and evolution candidates) truncated where the interpreter floors;
`true to f64` was `-1.0`; a float too large for `i64` converted to poison.
In the interpreter `sign(0.0)` was `1` (Rust's `signum`) and a `bool` could
not be cast to a number. Both now: `une`, shifts modulo the width (the
interpreter's `wrapping_shl`), `floordiv` floors with E0402/E0409 like `/`,
`uitofp` for unsigned and `bool`, saturating float-to-int (`fptosi.sat`,
Rust's `as`), `sign` -1/0/1, and the same in constant folding.

## 123. A `par for` worker's error could name another worker's line — **FIXED**

The position a runtime error reports was one global that every thread
wrote, so a failing iteration could be reported at the line another
thread had just stored (`par_for_index.iris` gave 9:18 or 9:9 at random).
Generated code now writes the calling thread's slot (`iris_loc_slot()`,
thread-local in the runtime); ten runs of the case give 9:18 every time.

## 124. The CUDA backend emitted placeholders — **FIXED** (GPU execution untested)

Unknown binary operators became `add i64 0, 0`, tensor operations called
`iris_tensor_op()` (NULL), any other instruction called
`iris_cuda_unsupported()`; kernels returned values, ignored the thread
index, and host code (`main`, `println`) was compiled for the GPU; nothing
could launch a kernel. The backend is rewritten:

- **Device code** for every function that works on numbers and tensors:
  all scalar operators with the CPU's checks (overflow, division by zero),
  tensor indexing against the tensor's own shape with bounds checks, calls,
  `panic`/`assert`, and whole-tensor operations on the device (`einsum` for
  any notation, `relu` `sigmoid` `tanh` `neg` `exp` `log` `sqrt` `abs`,
  reductions, transpose, reshape, element-wise arithmetic), allocated with
  device `malloc`. A function that uses anything else is left out as host
  code, with the reason in the module's header.
- **Kernels:** each device-code `par for` body becomes
  `{body}_kernel(start, end, env)`; a `@kernel` function becomes a map kernel
  `{f}_kernel(n, inputs..., out)`.
- **Errors:** a failing operation records its code, operands and source
  position in `__iris_dev_error`; the runtime reports it exactly as the CPU
  does.
- **`--gpu cuda`** builds a native program whose device-code `par for` loops
  run on the GPU: the PTX (clang's NVPTX backend, with the CUDA toolkit's
  libdevice when `sin`/`exp`/`pow` are used) is embedded, and
  `iris_cuda_launch` loads the driver, copies tensors and captures, launches,
  copies back. Loops that are not device code run on CPU threads, with a
  note at build time. No driver or GPU at run time is E0410.

**Tested, not verified on a GPU:** the device code compiles to PTX
(`tests/cuda_kernel_codegen.rs`); the same device code compiled for the CPU
computes the expected values and leaves the expected error records -- code,
operands, position -- for six kernels and all nineteen tensor operations
(`tests/cuda_device_code.rs`, `tests/cuda_device_tensors.rs`); a `--gpu
cuda` program builds and, without a driver, stops with E0410 at its `par
for` (`tests/cuda_offload.rs`). No NVIDIA hardware was available, so the
driver path (`iris_cuda_launch`) has not run a kernel.

## 125. PGO counted nothing and applied made-up weights — **FIXED**

`--emit pgo-instrument` declared counter globals that nothing incremented
and called compiler-rt symbols nothing linked; `--emit pgo-optimize` was
given an empty profile and stamped `branch_weights 1000:1` on every branch.
Now `--pgo-generate` builds a program that counts each block and adds the
counts to `IRIS_PROFILE_FILE` (default `iris.profile`) at exit -- also when a
runtime error stops it -- and `--pgo-use FILE` (native builds, or `--emit
pgo-optimize`) applies them: branch weights from the measured successor
counts, entry counts, a full LLVM `ProfileSummary`, `cold` on functions that
never ran. `pgo-optimize` without a profile is an error. **Tested:**
`tests/pgo_end_to_end.rs` records two runs (exact counts, accumulated),
applies them (a 1%-taken branch gets `200:19800`), and runs the optimised
build.

## 126. Python extensions could not be built, and lost most values — **FIXED**

`--emit python-ext` wrote C glue only, declaring functions under names the
compiled program does not have, so it never linked; any value other than a
number or `str` came back as `None`; a runtime error in IRIS code ended the
Python process. Now `--emit python-ext -o NAME.pyd` (`.so`) builds the
module: lists, maps, tuples, options, results (`err` raises
`NAME.IrisError`), records (dicts), choices (`"Variant"` /
`("Variant", ...)`), tensors (nested lists), arrays and slices convert both
ways, range-checked; handles (channels, closures, tasks) travel as capsules;
calls release the GIL; a runtime error, also from a `par for` worker,
raises `IrisError` with the full report and Python carries on.
**Tested:** `tests/python_extension_build.rs` builds a module and drives it
from Python (skipped where no Python with headers is installed). Verified
on Windows with Python 3.14 (MSVC build; the module is built with MinGW).

## 127. `iris service-daemon` replayed a script — **FIXED**

Its "telemetry" was a schedule: the regime was `(tick / 15) % 4` and
latency a table lookup, with no service involved. It is now a reverse
proxy in front of a real HTTP service (`--upstream URL`, `--listen PORT`):
each interval it measures the traffic -- p99, error ratio, rate, requests in
flight, cache hits -- classifies the regime, records how the active policy
fared there, and applies the policy with the least measured strain
(forward; shed with 429 over `--max-inflight`; serve the last good response
to a `GET`; throttle to the healthy rate), returning to forwarding after
three good intervals. **Tested:** `tests/service_daemon_proxy.rs` fails a
local service mid-run; the daemon serves from cache within an interval and
forwards again after it recovers. **Limits:** plain HTTP/1.1, one request
per connection, no TLS.

## 128. Binary ONNX output was malformed — **FIXED**

`opset_import` and `graph` had each other's field numbers (8 and 7), node
attributes were written to field 7 with integers in field 4, layers had no
weights and carried attributes ONNX does not define (`units` on a `Gemm`),
and `-o model.onnx` wrote the bytes as hex text. No tool could load it. Each
layer now becomes its ONNX operators with its parameters as initializers
(Dense as MatMul + Add, Conv, BatchNormalization, LayerNormalization,
Gather, GELU decomposed for opset 17, pooling, Flatten, Concat, Add,
Softmax), from `--weights FILE` (JSON; every parameter required, shapes
checked) or freshly initialised (Glorot, seeded by name). **Tested:**
`tests/binary_onnx_protobuf_output.rs` runs the ONNX checker
(`full_check`) on an MLP and a CNN and compares ONNX Runtime's output with
numpy's from the same weights, to 1e-5 (skipped without Python's `onnx`
and `onnxruntime`).

## 129. The TensorRT backend printed a plan — **FIXED** (engine build untested)

`--emit tensorrt` wrote a text "plan" ending "Status: NVIDIA TensorRT Engine
lowered successfully" and Rust FFI declarations as text; no engine existed.
It now compiles the `model` to ONNX (#128) and builds a serialized engine
with TensorRT's `trtexec` (`TENSORRT_ROOT` or `PATH`), with an optimisation
profile for named dimensions and `IRIS_TRT_PRECISION`; `-o model.engine`
writes it. Without TensorRT it is a toolchain error naming what to
install. **Tested:** the `trtexec` arguments (`tests/tensorrt_codegen.rs`);
no TensorRT was installed, so no engine has been built.

## 130. The default package registry was `example.com` — **FIXED**

Registry dependencies resolved against `https://iris-pkg.example.com`,
there was no way to publish, and an HTTP error page was parsed as the
index. The default is now `registry/` of this repository, served from
GitHub's raw files (live once pushed); a registry may also be a directory
or `file://` URL, entry URLs may be relative; `iris pkg publish` adds a
version (deterministic archive, SHA-256, never replaced), `iris pkg
search` finds packages and `iris pkg serve` serves a registry directory.
**Tested:** `tests/pkg_registry.rs` publishes two versions, installs and
runs a consumer from the directory (`^0.1`) and over HTTP (`^0.2`).

## 131. `iris upgrade` could install an archive as its executable — **FIXED**

It asked the old repository name, matched assets by "contains windows"
(possibly the installer), copied a `.tar.gz` download over the binary
unextracted, compared versions without their pre-release part (rc1 ==
rc2), and checked nothing. It now takes this target triple's archive (the
lightweight one when there is one), verifies GitHub's SHA-256 digest,
extracts the executable in process from `.zip` or `.tar.gz`, and orders
pre-releases. **Tested:** `tests/upgrade_logic.rs`; its network test
(ignored by default) downloaded v1.0.0-rc2 for x86_64-pc-windows-msvc,
verified it, extracted it and ran it.

## 132. Element-wise tensor arithmetic on mismatched sizes returned NULL — **FIXED**

The native runtime's tensor `+ - * /` and `reshape` returned NULL when the
sizes differed, and the program failed later where the NULL was used. Both
now stop with E0404 naming the two sizes; the GPU reports the same.

## 133. The preprocessor ignored `#define` values and described the wrong machine — **FIXED**

`#if BUILD == "beta"` was true whenever `BUILD` was defined, whatever its
value; `#define NAME VALUE` threw the value away, though the BOOK said the
directives "behave as they do in C"; `A || B && C` was `(A || B) && C`; a
true `#ifdef` nested in a skipped group ended the skip early. `WASM` was
defined on every machine, `WINDOWS`/`LINUX` named the host, not `--target`,
`DEBUG` meant the compiler itself was a debug build, and `-D` was not a
flag. Now `#if` has C's expression grammar and precedence (`defined`, `!`,
`&&`, `||`, parentheses, `==` `!=` on strings and integers, `<`-family on
integers, an undefined name is `0`); a valued `#define` substitutes its value
for later uses of the name -- on tokens, which keep the name's source
position, and never inside strings -- until `#undef`; nesting is tracked per
group (`#else` after `#else` is an error); the predefined symbols follow the
target and `-g` (`TARGET_OS`, `TARGET_ARCH` as strings); `-D NAME[=VALUE]`
adds one. **Tested:** 12 unit tests in `src/preprocessor.rs`;
`tests/test_conditional_compile.iris` on both backends. **Limit:** object
macros only; no function-like macros (IRIS has `defmacro` for those).

## 134. Runtime and library stubs that returned nothing — **REMOVED**

The C runtime exported `iris_call_closure` (returned 0), `iris_call_closure_void`
and `iris_dyn_call` (returned NULL) "for link compatibility"; generated code
calls closures and `dyn Trait` methods itself, and nothing called these.
`iris::inference::StubBackend` loaded any path and returned its input as the
model's output. All four are gone; the inference module's ONNX, TensorFlow
and LibTorch backends remain (LibTorch reports that it is not linked when it
is not).

## 135. `--emit onnx` was a "structural stub" — **FIXED**

It printed a protobuf-text-like sketch: `ir_version: 7`, Dense as `Gemm`
with no weights, GELU as `Gelu` (not an opset-17 operator), attributes ONNX
does not define. It now prints, in protobuf's text format, the very model
`--emit onnx-binary` writes (#128), initializers included: the binary and
text encoders share one message tree. **Tested:**
`tests/binary_onnx_protobuf_output.rs` parses the text with
`google.protobuf.text_format`, requires it to equal the binary model, and
runs the ONNX checker on it.

## 136. WebAssembly builds did not compile, and those that linked did not run — **FIXED**

The runtime failed to compile for `wasm32-wasip1`: `pthread_cond_timedwait`
(which WASI preview 1 lacks) sat in code compiled for every target (in the
last commit, 2026-09-17, and again in the async executor), and since
2026-10-21 `<setjmp.h>` (for #126's error traps) needs WebAssembly's
exception-handling proposal. A module that did link trapped at once:
LLVM IR's `main(argc, argv)` is not renamed `__main_argc_argv`, which
wasi-libc's start code calls, as clang renames C's. Now single-threaded
WASM sleeps where native code waits, error traps are compiled only where
setjmp works, and the WASM build names `main` for wasi-libc. A program
that reaches the network on `wasm32-wasip1` (no sockets in preview 1) is
error E0303 naming each call, instead of a module whose every connect
returns -1. **Tested:** `tests/wasm_target_codegen.rs` builds a program
with the WASI sysroot and runs it under Node's WASI (skipped without them),
and checks the network error and that unreached networking does not
trigger it. **Limit:** `wasm32-wasip2` sockets are untested.

## 137. `xs[i]` on a list compiled to a tensor access, and `x[i] += v` dropped the `+` — **FIXED**

Indexing anything but an array, slice or tensor took a "fallback": a tensor
read whose type was the list's own, so `xs[0] + "!"` on a `list<str>` was
"cannot add `list<str>` and `str`" and natively read the list's header as a
tensor; `xs[i] = v` was a tensor write. `arr[i] += 5` stored 5: the
operator was dropped for every index target. `s += "x"` failed on every
target (variable, field, index): `+=` was numeric addition, where `+`
concatenates. Native `char_at` returned a byte, splitting multibyte
characters, where the interpreter returned the character. Now `xs[i]` and
`xs[i] = v` are the bounds-checked list operations (E0403 with position,
both backends), compound assignment combines with the current element,
string `+=` concatenates, `char_at` counts characters natively too, and
`[]` on a string or a map is E0124 pointing to `char_at`/`str_index` or
`map_get`. **Tested:** `tests/test_index_assign.iris`, both backends.

## 138. Type errors the compiler let through, and types it guessed after lowering — **FIXED**

Completing the source type checker (type-system milestones 4 and 5,
`docs/history/architecture-vs-rustc.md` §4.2) found programs the compiler accepted
though they make no sense, and types it guessed:

- `?` in a function that does not return a result (`main() -> i64`) was
  accepted: its early return handed an `err` back from a function returning
  `i64`. It is now E0202, with what to do instead (`when`, `??`, `try`).
- `?`s carrying different error types in one `try` were accepted, and the
  `catch` parameter had no type; now the parameter has the error type the
  body's `?`s carry, and a second type is E0202.
- A list given values of different types (`push(xs, ok(1))`, then
  `push(xs, none())`) was accepted, typed by its first value: later reads
  took every element for that type. Now E0202.
- `concat` accepted any argument; it takes strings (E0110).
- An `option` compared with a number was caught only by lowering, and a
  type error found by the checker was reported only if lowering accepted the
  program. The checker's type errors now always stand, with the same fixes.
- Inference after lowering guessed what the source said: the success side
  of the `err` a `?` returns, a generator's list (from the function's
  declared `list<T>`), a channel's element (from its `send`s), a top-level
  `var history: list<f64> = list()`, an effect handler's continuation, and
  `none`/`ok`/`err` in generic and `async` bodies. Lowering now takes these
  from the source, and leaves no value untyped (0 of the corpus's values,
  from 274); one nothing determines is E0207 at once.

**Tested:** `tests/typeck_milestones.rs`; `tests/diagnostic_quality.rs`
(every E0202/E0207/E0208/E0209 among its 51 cases comes from the checker);
`tests/typeck_agreement.rs` (the checker against the IR on the corpus).
**Limits:** in `docs/history/architecture-vs-rustc.md`, milestone table.

## 139. The ONNX shim leaked, double-freed and ignored ONNX Runtime errors — **FIXED**

`src/runtime/onnx_shim.c` (found 2026-12-19, after the Linux build warned
about two unchecked results):

- `SetIntraOpNumThreads` and `GetAllocatorWithDefaultOptions` results were
  ignored (`warn_unused_result` off Windows): a failure leaked its status,
  and a failed allocator call would have crashed later.
- When an output could not be converted, the shim freed the outputs array
  but left the caller's pointer set; `iris_mlrt_run_single` then freed it
  again.
- Every successful run leaked the input and output names ONNX Runtime
  allocated, and `onnx_get_input_name`/`onnx_get_output_name` leaked one
  allocation per call. Error paths leaked input tensors, converted outputs
  and output values.
- A batch containing an input the runtime could not build passed NULL, which
  was dereferenced; more inputs than the graph takes read memory that was
  never set; every output was copied as float32, over-reading one-byte
  bool/uint8 outputs.

Each function now releases what it acquired on one cleanup path, leaves
`*outputs` NULL after a failure, returns names copied into the IRIS
allocator, and converts numeric output types (others are rejected).
**Verified** (Windows x64, ONNX Runtime 1.26 and the inbox 1.17; Linux x64
guest under QEMU, 1.32): `scripts/check_onnx_shim.py` with
`tests/fixtures/runtime_onnx.c` runs every failure path then inference under
AddressSanitizer, and bounds heap growth on one session: 0.0 bytes per
cycle on Linux by exact `mallinfo2` accounting, where the original shim
grows 320. **Limits:** Linux was a cross-built guest, not a native host;
macOS and ARM64 were not run; LeakSanitizer is not used, because ONNX
Runtime keeps process-lifetime allocations.

## 140. ONNX, LibTorch and TensorFlow inference failed in the interpreter — **FIXED**

The interpreter called native externs with integer and string arguments
only, so an `MLTensor` went in as 0 and the native tuple came back as a raw
pointer: `GetElement on non-tuple value` for ONNX and LibTorch, and
`list_len: not a list` for TensorFlow batches. `run`, `run_multi`,
`pytorch_train_step` and the ONNX name lookups now convert through native
tensors, with the native backend's results for the same inputs.
**Verified** on Windows with ONNX Runtime 1.17 and 1.26, LibTorch and the
TensorFlow C library: `tests/fixtures/stdlib_onnx.iris`, `stdlib_torch.iris`
and `stdlib_tensorflow.iris`, including rounds of refused tensors followed
by inference and, for LibTorch, an SGD step, pass on both backends with the
IRIS allocator balanced. The earlier interpreter failed all three.
`tests/stdlib_coverage.rs` runs them on both backends. **Limits:** LibTorch
and TensorFlow were not run on Linux or macOS.

## 141. Concurrent first use of ONNX Runtime reported it missing — **FIXED**

`iris_ort_api()` set its "attempted" flag before loading the library, so a
second thread calling it during the first load returned NULL: "ONNX
Runtime not found" while it was installed. The TensorFlow loader raced the
same way. Both now load once through `InitOnceExecuteOnce` (Windows) or
`pthread_once`. **Verified** on Windows: `runtime_onnx threads` releases 8
threads into their first `session_create` together, then runs 1,600
inferences concurrently on one session; 20 of 20 processes pass, and 0 of
20 pass with the old loader. Passed 3 of 3 in the Linux guest. **Limits:**
not run under ThreadSanitizer, because ONNX Runtime is not instrumented.

## 142. ONNX Runtime telemetry grew memory per session and failed run — **FIXED**

On Linux, ONNX Runtime 1.32 keeps a telemetry event in memory for each
session it creates and each run that fails, when it cannot upload them. With
ONNX Runtime's default, 1,000 failure cycles grew its heap by 711 KB. The
shim now calls `DisableTelemetryEvents` when it opens a model, which also
stops usage data being sent; `IRIS_ONNX_TELEMETRY=1` keeps ONNX Runtime's
default. **Verified** in the Linux x64 guest (QEMU, ONNX Runtime 1.32.0,
`mallinfo2` accounting): 4,000 failure cycles grew the heap by 4.6 KB in
all, none of it over the last 2,000; 1,000 session open-and-close cycles
grew 4.1 KB over the last 500, against 34.7 KB for the earlier shim. On
Windows (1.26) private memory grew 0.0 bytes per cycle either way.
**Limits:** a failed `DisableTelemetryEvents` call is reported and the
model still opens, with ONNX Runtime's default.

## 143. A native ML batch with a malformed tensor crashed TensorFlow — **FIXED**

`run_multi` and `pytorch_train_step` passed NULL to the backend for a tensor
whose shape did not match its values. The TensorFlow shim dereferenced it:
`tf_run_multi` with one such tensor stopped a native program with an access
violation (0xC0000005, Windows, reproduced with the rc6 release compiler).
The runtime now refuses the batch before calling any backend and returns an
empty list (at that time 0.0 for a training step, `NaN` since #284), as the interpreter does; the
TensorFlow shim also rejects a NULL first input. **Verified** on Windows on
both backends: the reproduction returns an empty list, and
`tests/fixtures/stdlib_tensorflow.iris` and `stdlib_torch.iris` refuse such
tensors in runs, batches and training steps, then infer correctly, with the
IRIS allocator balanced. **Limits:** the LibTorch plugin was not changed;
it is no longer handed NULL inputs from IRIS.

## 144. A handler that uses the result of resume gives wrong answers — **FIXED** (now a compile error)

Found 2026-12-19 while rewriting `examples/04_safety/handlers.iris`. When a
handler did more with `k(...)` than return it, the two backends disagreed and
neither was right:

```iris
extern def ask(value: i64) -> i64
val r = handle { ask(1) + 10 } with { ask(v) -> resume(k) => k(v * 2) * 100 }
```

`resume` answers the effect call with its value and the handle block carries
on; it does not run the rest of the block and return its result, which is
what `k(v * 2) * 100` assumes (that would need the rest of the block captured
as a function, a delimited continuation, which IRIS does not implement). The
interpreter returned from the handler at `k(...)` and gave 12; native code
generation failed.

**Fixed 2026-12-21** by rejecting it. A handler arm may use its continuation
only as its result, `k(value)`, in any branch (`if`, `when`, block tails);
anything else is error E0103 on both backends, with a help line showing how
to transform the handle expression's value instead
(`check_handler_continuations` in `src/lower/mod.rs`, run once on the source
before either lowering path). Every resume handler in the repository already
had the allowed form. Tests: `tests/test_resume_result_error.iris` (must
fail), `tests/test_resume_values.iris`.

Fixing it exposed three native bugs in the same path, all **fixed**, and all
**Verified** on both backends with the debug compiler on Windows:

- resuming with a computed scalar, `k(v * 2)`, failed codegen: `ResumeCont`
  treated every `%v` value as a pointer (`ptrtoint ptr %v3` on an `i64`). It
  now widens by type.
- the runtime calls every handler as `i64 (ptr, i64 x7)`, so a handler with an
  `f64` parameter read its argument from the wrong register and saw 0
  (`k(x + 0.25)` gave 0.25). Each handler now gets an adapter
  (`emit_handler_adapters` in `src/codegen/llvm_ir.rs`) that converts the
  carriers to the declared types and the result back.
- a `bool` effect argument failed codegen (`ptrtoint i1`); narrower integers
  now widen with `zext`/`sext`, and `f32` arguments and results convert too.

## 145. A constant initialised by calling a function never finished — **FIXED**

Found 2026-12-19 while rewriting `examples/03_types/macros.iris`:

```iris
const def nine() -> i64 { return 9 }
const NINE: i64 = nine()
```

The interpreter stopped with E0408 (stack overflow) at the constant and the
native program hung before `main`. Not specific to `const def`: any function
called by a constant's initialiser did it. Every function's prologue lowers
the global constants' initialisers, so `nine`'s own prologue called `nine`.
Two constants could also form a cycle through each other's functions
(`helper`'s prologue lowered `GREETING`, whose `greet` lowered `VIA`, whose
`via` called `helper`).

**Fixed 2026-12-21.** A function that some constant's initialiser can reach
now lowers only the constants its body names, and those they depend on
(`set_const_init_reach` in `src/lower/mod.rs`). Functions no initialiser
reaches are unchanged. A truly circular definition, where the function a
constant calls uses that constant, is error E0103 naming both. Tests:
`tests/test_const_initialisers.iris` (const defs, plain and transitive calls,
`str` constants, a reached function using another constant),
`tests/test_const_cycle_error.iris` (must fail). Also: `static_assert`,
mentioned in the writing guide, was handled only by the compile-time
evaluator's unit test; source code that called it failed with E0100. Fixed
2026-12-22, see #149.

## 146. A function could not return a closure that captures — **FIXED**

`def adder(n: i64) -> |i64| -> i64 { return |x: i64| x + n }` was rejected
with E0202: "`adder` returns `fn(i64) -> i64`, but this value is
`fn(i64, i64) -> i64`". A lambda's IR type lists its captures ahead of its
parameters (closure calls skip them), and the IR return check compared the
whole list. **Fixed 2026-12-21**: the check accepts a closure whose trailing
parameters and result match the declared type (`closure_fits` in
`src/pass/type_infer.rs`). **Verified** on both backends, natively with
`IRIS_LEAK_CHECK=1`: several captures, a captured `str`, closures returned
from `if` branches, a closure capturing a closure parameter, and one built
per loop iteration (`tests/test_returned_closures.iris`). Calling a call's
result directly, `pick(true)(7)`, was recorded here as a parse error; it was
worse than that, and is fixed 2026-12-22, see #148.

## 147. Number parsing and reading differed between the backends — **FIXED**

Native `parse_i64(" 7 ")` and `parse_f64(" 2.5 ")` returned `none` (no
trimming); `parse_f64("1e400")` was `none` and `parse_f64("0x10")` was 16,
where the interpreter gives `inf` and `none`. `read_i64`/`read_f64` read one
`scanf` token natively, leaving the rest of the line for the next
`read_line`, while the interpreter read a whole line and stopped the program
on anything that was not a number. **Fixed 2026-12-21**: the native runtime
parses with the interpreter's (Rust's) grammar, `read_i64`/`read_f64` read one
whole line on both backends and give 0 for a line that is not a number or at
end of input, and native `read_line` reads lines of any length and drops a
trailing `\r`. Use `read_line` with `parse_i64`/`parse_f64` to tell bad input
from 0. Test: `tests/test_parse_numbers.iris`.

## 148. Calling a call's result dropped the call — **FIXED**

#146 recorded `pick(true)(7)` as a parse error. On a line of its own it was
worse: the parser's postfix loop took `[`, `.`, `?` and `??` but not `(`, so
the `(7)` was left over and parsed as the next statement, which needs no
separator. `val a = pick(true)(7)` bound the closure and threw the call away,
and `assert(a == 14)` then failed with "cannot compare `fn(i64) -> i64` and
`i64`" — or, with the value unused, nothing failed at all. Inside an
argument list it was a parse error.

**Fixed 2026-12-22.** A `(` on the same line after any expression calls its
value (`parse_postfix_call` in `src/parser/parse.rs`): the parser binds the
value to a fresh local and calls that, as a closure held in a local is
called. A `(` that starts a line still begins a new expression, as with `[`
(`tests/diagnostics/ok_paren_on_next_line.iris`). `iris fmt` formats it
(`fmt_postfix_after`). Calling a value that is not a function is E0118 naming
the expression, not the local; named arguments are refused as for any
closure. **Verified** on both backends and natively with
`IRIS_LEAK_CHECK=1` under strict ownership (`tests/test_call_result.iris`):
`pick(..)(..)`, `adder(adder(1)(2))(3)`, a parenthesised lambda, a method's
result, inside arithmetic and arguments, and once per loop iteration.
Changes accepted programs: `expr (x)` on one line was two statements and is
now a call (see the changelog).

## 149. `static_assert` could not be called — **FIXED**

The VS Code extension offered `static_assert`/`const_assert`, and the
compile-time evaluator implemented them, but nothing connected them to
source: a call failed with E0100 "cannot find" (#145).

**Fixed 2026-12-22.** `static_assert(cond)` and `static_assert(cond, "message")`
(and `const_assert`) are checked when the program compiles, in every
function and impl method whether or not it runs (`check_static_asserts` in
`src/lower/mod.rs`), and leave nothing to run on either backend. A false
condition is the new error E0130 naming the message; so is one that needs a
value only known at run time (a local, a non-`const def` function, a
constant computed by a builtin), with a note saying which. A type error in
the condition is reported as that. A program defining its own function
named `static_assert` calls it instead. **Verified** on both backends
(`tests/test_static_assert.iris`; diagnostics
`tests/diagnostics/static_assert_false.iris`,
`static_assert_runtime_value.iris`). **Limits:** only inside a function —
at the top level it is E0005, with a hint saying so. The condition may use
literals, constants, `const def` calls, `if`, blocks, `while`/`for` and
`str`/`f64`/`bool` values, and a brought module's constants and `const def`s
(`geom.area(3)`, `geom.SIDES`, or by plain name when `pub`); `when`, records,
lists, maps, other method calls and `break`/`continue` are E0130 ("not a
compile-time value"). A const generic parameter is not known to it either:
`static_assert(N > 0)` in `def f[T, const N: usize](..)` is E0130, because the
assertion is checked once, not per instantiation.

## 150. The compile-time evaluator disagreed with the program — **FIXED**

Found 2026-12-22 by #149, which made it reachable from source; until then it
only sized `[T; N]` arrays. On `const def` bodies:

- a `return` inside an `if` or a loop left only the `if`, so
  `if n <= 1 { return 1 }; return n * fact(n - 1)` recursed to the depth
  limit;
- an `if` block ran on a copy of the variables, so
  `var r = x; if x > hi { r = hi }; return r` returned `x`;
- a called `const def` could read its caller's locals;
- `-n` was not checked for overflow, unlike the program's own `-`;
- a constant using one declared after it was left unknown.

**Fixed 2026-12-22** (`src/pass/const_eval.rs`): nested scopes, a `return`
that unwinds to its call, callees that see only the constants and their
parameters, checked negation, and constants evaluated in rounds. **Verified**
by unit tests (`test_ctfe_agrees_with_the_program`) and through
`static_assert` in `tests/test_static_assert.iris`.

## 151. A constant could not use one whose name sorts after it — **FIXED**

Found 2026-12-22. Every function's prologue lowered the global constants in
name order, so

```iris
const B: i64 = 20
const A: i64 = B + 1
```

failed with "cannot find `B`" (once per function), whatever the declaration
order. The type checker typed them in the same order.

**Fixed 2026-12-22.** Constants are lowered and typed in dependency order,
depth-first in name order (`set_const_init_reach` and
`const_prologue_order` in `src/lower/mod.rs`), so a program that compiled
before keeps the same order, and its IR, by construction (not compared
against an older build). Constants that use each other in a circle are E0103
naming the circle. Only uses that reach a constant count: a local, closure
parameter or pattern binding in an initialiser that shares a constant's name
does not (`free_symbol_uses` in `src/compiler.rs`, the scoping used to merge
a brought module); counting it had made `const A: i64 = { val A = 3; A + 1 }`
a circle, though it compiles with the Dec 19 release. **Verified** on both
backends (`tests/diagnostics/ok_constant_uses_later_constant.iris`,
`ok_constant_local_shares_a_name.iris`, `constant_cycle.iris`,
`tests/test_static_assert.iris`).

## 152. A closure called with too many arguments dropped them — **FIXED**

Found 2026-12-22: with `val f = adder(1)`, `f(2, 3)` compiled and printed 3
on both backends, the extra argument ignored. The type checker compared a
closure call's arguments only when the counts matched.

**Fixed 2026-12-22.** A positional call of a closure whose type is known
must give exactly its parameters, or it is E0109 ("`f` takes 1 argument but
2 were given"; "this closure" for `adder(1)(2, 3)`). **Verified**:
`tests/diagnostics/closure_wrong_argument_count.iris`. **Limit:** a closure
whose type the checker does not know (an unmodelled builtin's result) is
not counted.

## 153. `spin_once(ctx, 0)` never delivered a waiting message — **FIXED**

Found 2026-12-22; `projects/rf_emitter_tracker/ros_link.iris` worked around
it by polling with `spin_once(ctx, 1)`. The ROS 2 bridge's `spin_until`
(`src/runtime/ros2/bridge.cpp`) checked its deadline before running the
executor, and a 0 ms deadline has passed on entry, so `spin_once(ctx, 0)`
returned `EVENT_NONE` without spinning: only events an earlier, longer spin
had queued came out. Measured before the fix, on both backends: with a
matched publisher and subscription and two messages published, 100 calls of
`spin_once(ctx, 0)` over about a second delivered neither.
`client_wait_response` and `action_wait_result` had the same gap at 0 ms;
`take_*`, `wait_for_message` and `executor_spin_once` already ran the ready
work first.

**Fixed 2026-12-22.** `spin_until` runs the executor at least once: when
the deadline has already passed (0 ms, or a wait for the spin lock that used
it up) it executes the work that is ready, without waiting for more
(rclcpp's `spin_some`), and then reports. `spin_once(ctx, 0)` delivers what
is waiting, one event per call, and returns `EVENT_NONE` at once when
nothing is; `ros_link.iris` polls at 0 ms again. **Verified** on Windows
Humble with Cyclone DDS: `ros2_live_spin_once_zero_delivers_waiting_messages`
(`tests/ros2_live.rs`) gets both messages in two calls, in order, natively,
in the interpreter and through ORC, and the same program fails on the
previous bridge natively and in the interpreter. The rest of
`tests/ros2_live.rs`, which now also runs every program in the interpreter,
passes; `iris test projects/rf_emitter_tracker/ros_link.iris` passes 3 of 3;
`projects/lifecycle_sensor_fusion`, which drains events with 0 ms spins,
passes on both backends. **Limits:** a 0 ms spin runs only the work that is
ready when it starts, so a message still in transit from another process
arrives on a later call; not rerun on Linux. A bridge built before the fix
keeps the old behaviour: rebuild it (`python build_ros2_bridge.py`) and
replace any copy `IRIS_ROS2_LIB` names.

The live tests had a gap of their own: `std.ros2` loads the library
`IRIS_ROS2_LIB` names first, so when it named another copy, the native and
ORC runs exercised that copy instead of the bridge built in the repository,
and this test failed against a stale one. `tests/ros2_live.rs` now points
`IRIS_ROS2_LIB` at the repository's bridge for every backend, and says so
when it overrides a different value.

## 154. `try_recv` of a channel other than `chan<i64>` was not a type error — **FIXED**

Found 2026-12-22 while building `projects/rf_emitter_tracker`
(`scanner.iris` used the builtin `chan_try_recv` instead). `std.async`
declared `try_recv(ch: chan<i64>) -> option<i64>`, but a call with any other
channel got no error. Measured before the fix, with `val ch: chan<str>`
holding `"hello"`:

- `to_str(unwrap(try_recv(ch)))` stopped natively with
  `unbox_i64 type mismatch (tag=5)` and printed `hello` in the interpreter;
- with `val s = unwrap(try_recv(ch))`, the correct line `"got: " + s`
  failed with E0101 "cannot add `str` and `i64`"; the call itself was not
  reported.

The type checker decided whether a definition shadows a builtin by the name
as written. A brought module's functions are registered under a mangled name
(`async__try_recv`), so the checker missed the shadow and typed
`try_recv(ch)` by its own builtin rule (any channel, `option` of its
element). Lowering tests the name as written and as resolved, so it called
the `chan<i64>` function, and neither compared the argument with the
parameter. `channel_len` in the same module, with the same parameter type
but no builtin rule in the checker, was already rejected with E0110. The
other standard-library functions in this position are `min` and `max`
(`std.iter`, of a list): `max(3, 4)` with `std.iter` brought was already
E0109 from lowering, and is now E0109 from the checker.

**Fixed 2026-12-22.**

- `try_recv[T](ch: chan<T>) -> option<T>` in `src/stdlib/async.iris`, so
  `try_recv` of a `chan<str>` is an `option<str>`. The public-API snapshot
  `docs/stdlib-api.txt`, and its pin in `docs/rc6-language.txt`, record the
  new signature.
- The checker also tests the resolved name, as lowering does
  (`infer_builtin_inner`). A module function that shadows a builtin is
  typed by its declaration, for the program's own modules as well.

**Verified** on both backends: `tests/test_try_recv_any_element.iris` (`str`,
`f64`, record and `i64` channels), `tests/test_try_recv_and_listen.iris`
(unchanged), `tests/diagnostics/ok_try_recv_str_channel.iris`. The checker
change is covered by `a_brought_function_shadows_a_builtin_for_the_checker_too`
(`tests/diagnostic_quality.rs`): a local module that declares the old
`chan<i64>` signature, called with a `chan<str>`, is E0110 at the argument.
With only the checker change reverted, that program compiled (measured).

**Also fixed 2026-12-22**, the rest of `std.async`'s channel helpers:
`channel_len`, `recv_timeout_ms` and `select_first` take a channel (or a
list of channels) of any element type, and `channel_bounded[T]` and
`channel_unbounded[T]` make one. Their element type comes from the binding
(`val ch: chan<str> = channel_bounded(4)`) or, with none, from what the
program sends on the channel: lowering now takes a type parameter that only
the result mentions from the checker, which saw the later `send`
(`infer_generic_fn_subs`'s callers in `src/lower/calls.rs`). A channel that
nothing determines (made and only measured) is E0207, whose message now
gives the name as written and the result's real shape: "annotate the
binding (e.g. `val x: chan<...> = channel_bounded(...)`)". It used to say
`async__channel_bounded` and `val x: T<...>`. Verified on both backends by
`tests/test_async_channel_helpers_any_element.iris`, with
`tests/test_contract_channels.iris` and `tests/test_nursery.iris`
unchanged; `tests/diagnostics/channel_bounded_element_unknown.iris` pins the
E0207. A program that made an unannotated channel with these helpers and
never sent on it compiled before (as `chan<i64>`) and is now that E0207.

The "parameter `ch` is declared here" label of such an E0110, for a
function of a brought module, was drawn against the caller's file (for
`channel_len(ch)` in a six-line program, at an empty line 7). Spans are
offsets into one file, so the checker now names the declaration in a note
instead when caller and callee come from different files: "parameter `ch`
of `tune` is declared in module `radio`" (`declaring_module` in
`src/lower/mod.rs`). A function of the program's own file keeps its label.
`a_brought_function_shadows_a_builtin_for_the_checker_too` checks the
note, and that no second span is drawn.

## 155. `list_sort` had no type rule — **FIXED**

Found 2026-12-22 while building `projects/rf_emitter_tracker`. The type
checker had no rule for `list_sort`, and lowering ignored its argument's
type. Measured before the fix, on both backends unless stated:

- `list_sort(5)` passed `iris check`; native code generation then failed in
  LLVM (`call void @iris_list_sort(ptr 5)`).
- A fixed-size array (`[5, 2, 8]` is `[i64; 3]`) crashed natively (access
  violation) and was left unsorted in the interpreter.
- A `list` of records was left unsorted, with no error.
- A `list` of a `choice` was sorted natively but not in the interpreter.
- `list<i32>` and `list<bool>` were sorted natively but not in the
  interpreter, whose in-place sort compared only `i64`, `f64`, `f32` and
  `str`. (`list_sorted` used `irvalue_cmp`, which also orders `i32` and
  `bool`.)
- `val s: str = list_sort(xs)` was accepted, and printed `0`.

**Fixed 2026-12-22.**

- `list_sort(xs)` takes a `list<T>` (or `&mut list<T>`) where `T` is a
  number, `bool` or `str`. Anything else is E0110: "`list_sort` takes a list,
  but this argument is `i64`" or "`list_sort` cannot order `Reading`
  values", each with a help line. The checker's rule says it at the call.
  Lowering makes the same judgment on the concrete type (`list_sort_diag`
  in `src/lower/errors.rs`, which both use), so it also catches an instance
  of a generic function (`sorted[T]` called with a `list<Color>`) and an
  element type that is only solved after the call.
- The interpreter's in-place sort uses `irvalue_cmp`, like `list_sorted`
  and the C runtime's `iris_val_compare`.

What it does is unchanged. It sorts in place, ascending: numbers by value,
`false` before `true`, and `str` by bytes, so `"Banana"` comes before
`"apple"`. Its value is lowering's unit stand-in, `i64` `0`, so
`val s: str = list_sort(xs)` is now E0202.

**Verified** on both backends: `tests/test_list_sort.iris` (`i64`, `i32`,
`f64`, `f32`, `bool` and `str` lists, empty and one-element lists, and a sort
through `&mut`). Diagnostics: `tests/diagnostics/list_sort_not_a_list.iris`,
`list_sort_array.iris`, `list_sort_records.iris` and
`list_sort_generic_instance.iris`. All four are also rejected with the
checker off (`IRIS_TYPECK=off`), by lowering alone.

**Limits:** a `choice` is ordered by declaration if its variants hold nothing.
One with a payload is refused: sort a list of keys, or give it an `impl Ord`.
Tuples and records with `impl Ord` are ordered since 2026-12-26.

## 156. The list builtins typed every list as `list<i64>` — **FIXED**

Found 2026-12-22, looking for other builtins with #155's defect. The
runtime-builtin table (`runtime_builtin` in `src/lower/mod.rs`) gave each of
these builtins one fixed result type, and the checker had no rules for them.

Measured before the fix, on both backends, with the checker on and with it
off (`IRIS_TYPECK=off`) unless stated:

- A correct use of the result of `list_reverse`, `list_sorted`,
  `list_unique`, `list_take`, `list_drop`, `list_flatten` or `list_min` of a
  `list<str>` (`list_get(list_reverse(xs), 0) + "!"`, `list_min(xs) + "!"`)
  was E0101 "cannot add `i64` and `str`": the result was typed `list<i64>`
  or `i64`. `list_min` of a `list<f64>` was E0101 "cannot add `i64` and
  `f64`". Reading a pair from `list_zip` or `list_enumerate` was E0124
  "`.N` takes an element of a tuple, but this is `i64`".
- `list_index_of(xs, "y")` of a `list<str>` gave the wrong index natively
  (the assert on it failed). The interpreter was right.
- `list_sum` of a `list<str>` passed `iris check` and printed `0`.
- A program using `list_map`, `list_filter`, `list_reduce`, `list_any` and
  `list_all` over a `list<str>` got two E0101 errors from the checker, the
  first on `list_map`'s result. With the checker off it ran correctly, so
  lowering typed them right.
- Natively, `list_sorted` did not build: "use of undefined value
  '@iris_list_sorted'".

Read from source, not run: the C runtime has no `iris_list_unique`,
`iris_list_zip`, `iris_list_enumerate` or `iris_list_flatten` either (their
probes stopped at the type errors above). Its `list_min`, `list_max`,
`list_index_of` and `list_count` compare `i64` elements only, and its
`list_min` of an empty list returns `0`, where the interpreter returned
unit.

**Fixed 2026-12-22.** `src/lower/list_builtins.rs` lowers the family by the
argument's type. `list_reverse`, `list_take` and `list_drop` keep their
runtime calls, which copy elements of any type, and `list_sum` keeps its
call, which adds numbers. The others are expanded into loops over the list
(as `list_hofs.rs` does for `map`), so both backends run the same IR. The
checker has the matching rules (`infer_builtin_inner`). Both judge the
argument with `list_arg_diag` (`src/lower/errors.rs`):

- `list_sorted`, `list_min` and `list_max` need an ordered element (a
  number, `bool` or `str`);
- `list_unique`, `list_index_of` and `list_count` need one they can
  compare;
- `list_sum` needs a number ("`list_sum` cannot add `str` values");
- `list_flatten` needs a list of lists;
- `list_index_of` and `list_count` look for a value of the element type.

**Verified** on both backends: `tests/test_list_builtins_any_element.iris`
(`str`, `f64`, `bool` and `i64` lists, every builtin above, and the closure
forms over `str`). Four mutated asserts each failed on both. Diagnostics:
`tests/diagnostics/list_sum_strings.iris`, `list_min_records.iris`,
`list_flatten_not_nested.iris` and `list_index_of_wrong_value.iris`. With
the checker off, lowering gives the first three the same message.

**Limits:** `list_min` and `list_max` of an empty list give the element
type's zero (`0`, `0.0`, `false`, `""`), the same as a list holding that
value: check `list_len` first when the difference matters (tested for
`i64`, `f64` and `str`). `list_unique` looks numbers, `bool` and text up in a
map (since 2026-12-26); other elements are compared with each one kept, so the
time is quadratic in the number of distinct ones.

## 157. `false < true` was false natively — **FIXED**

Found 2026-12-22 while testing #155's `bool` sort. Measured before the fix:
natively, `assert(f < t)` failed with `val f = false` and `val t = true`.

Read from source, not run: the native backend compared `bool`s with a
signed `icmp` on LLVM's `i1`, in which `true` reads as `-1`. The
interpreter had no ordering for two `bool`s, so `<` on them reached its
type-error case.

**Fixed 2026-12-22.** The native backend compares `bool`s unsigned, like
`u8` (`unsigned_operand` in `src/codegen/llvm_ir.rs`), and the interpreter
orders `false` before `true`. **Verified** on both backends:
`tests/test_bool_ordering.iris` (`<`, `<=`, `>` and `>=`, through a
parameter, and a `list_sort` of `bool`s). A mutated assert failed on both.

**Limits:** tested for those operators and `list_sort`; `list_min` and
`list_max` of a `list<bool>` are tested in #156's file.

## 158. `map_keys` gave text keys, and `sorted_keys` did not build natively — **FIXED**

Found 2026-12-22. Both backends keep each map key as text (read from
source: the interpreter through `value_text`, the C runtime through
`iris_value_to_str`). Measured before the fix:

- With `ks = map_keys(m)` of a `map<i64, str>`, `list_get(ks, 0) + 1` was
  E0101 "cannot add `str` and `i64`" on both backends: lowering typed the
  keys `list<str>`. The checker's rule said `list<i64>` (read from source).
- Natively, `sorted_keys` did not build: "use of undefined value
  '@iris_sorted_keys'". The interpreter ran it.

Read from source, not run: the interpreter's `sorted_keys` sorted the keys
as text, which puts `10` before `7`. `map_entries` was typed `list<str>`.
The interpreter built `"k:v"` strings, and the C runtime built key/value
records.

**Fixed 2026-12-22.** `lower_map_key_builtin` (`src/lower/list_builtins.rs`)
reads each key back as the map's key type: `str` as is, integers through
`parse_i64`, floats through `parse_f64`, and `bool` as `"true"`.
`sorted_keys` sorts the result by that type, and `map_entries` is a
`list<(K, V)>`. The checker has the matching rules. Both judge the argument
with `map_keys_diag`: `map_keys` of a `map<Point, str>` is E0110
"`map_keys` cannot give back `Point` keys".

**Verified** on both backends: `tests/test_map_keys_any_type.iris` (`i64`,
`i8`, `i32`, `u8`, `str`, `f64` and `bool` keys; negative keys; `f64` keys
`0.1 + 0.2` and `1.23456789012345` read back equal; key order; entries).
Mutated asserts on key order and sorting failed on both. Diagnostic:
`tests/diagnostics/map_keys_record_keys.iris`, the same message from
lowering with the checker off. `tests/test_map_entries.iris`,
`test_differential_regressions.iris`, `test_contract_containers.iris`,
`test_mature_stdlibs.iris` and `test_quick_wins.iris` pass unchanged on both
backends.

**Limits:** a key with a `drop` cannot be listed (E0110). Since 2026-12-26 keys of
every other type can be, and number keys come by size: 2 before 10.
`map_entries` changed type here, from `list<str>` to `list<(K, V)>`, so a program
that used its entries as text no longer compiles.

## 159. Natively, an element of a `list<u8>` could not be compared — **FIXED**

Found 2026-12-22 (#155's limit). Measured before the fix: reading an
element of a `list<u8>` back and comparing it failed to compile natively,
with "'%v8' defined with type 'i8' but expected 'ptr'". The interpreter was
right.

Read from source, not run: the element was unboxed to its own LLVM type
(`i8` for `u8`), but the code generator recorded every scalar other than
`i64`, `i32`, `f64`, `f32` and `bool` as `ptr`, and the comparison used that
type. `i8`, `u32`, `u64` and `usize` elements, and a value received from a
`chan<u8>`, went through the same table.

**Fixed 2026-12-22.** `ListGet`, `ListPop` and `ChanRecv` record a scalar
element's own LLVM type (`llvm_type_complete`). **Verified** on both
backends: `tests/test_extended_int_lists.iris`. It covers a `list<u8>`
(read in a loop, compared, sorted, `list_min` and `list_max`), a
`list<u32>` (compared, `list_index_of`), a `list<u64>` (sorted, compared,
`list_max`), `list<i8>` and `list<usize>` (compared), and a `chan<u8>`.
Mutated asserts failed on both.

**Verified 2026-12-23.** The same test now pops all five integer types on
both backends. It checks the high bit of `200 to u8`, the sign of `-3 to i8`,
the full width of `9000000000 to u64` and the remaining byte list.

## 160. A deque took values of any type — **FIXED**

Found 2026-12-22. Measured before the fix: after `deque_push_back(d, "a")`,
with no error, `deque_front(d)` printed `2011498414016` natively and `a` in
the interpreter.

Read from source, not run: the runtime's `deque_*` functions take and
return `int64_t`, so natively the string was passed as a number (the
printed value looks like its address). `std.deque` is a `list<i64>` too.

**Fixed 2026-12-22.** The checker and lowering both use one rule
(`deque_arg_diag`). `deque_push_back` and `deque_push_front` take an `i64`,
and every `deque_*` builtin takes a deque (a `list<i64>`). Pushing a `str`
is now E0110 "`deque_push_back` holds `i64` values, but this is `str`",
with a help line pointing to `list`.

**Verified** on both backends: `tests/test_deque_builtins.iris` (a mutated
assert failed on both). Diagnostics: `tests/diagnostics/deque_push_str.iris`
and `deque_len_not_a_deque.iris`. With the checker off, lowering gives both
the same message.

**Fixed properly** 2026-12-23: a deque holds values of any one type. The
builtins are lowered to the list operations they are (`lower_deque_call`) for
every element type but `i64`, which keeps the runtime's own functions; the
checker gives `deque_new()` a fresh element type and fixes it from what is
pushed. Pushing a second type is E0110 "this deque holds `str` values, but
this is `i64`".

**Verified** on both backends, with the same output:
`tests/test_deque_any_type.iris` (strings, records, floats and options at both
ends) and the fixtures `deque_push_str.iris` (now `ok`) and
`deque_len_not_a_deque.iris`.

## 161. Runtime builtins took any arguments, and several gave wrong native results — **FIXED**

Found 2026-12-22 while bug hunting for a stable build. About 80 more built-ins
were found and fixed on 2026-12-24; see #231.

**Measured before the fix** (this session's binary; checker clean on each):

| Call | Native | Interpreter |
|---|---|---|
| `regex_find_all(1, 2)` | access violation (0xC0000005) | `0` |
| `env_get(5)` | access violation | empty string |
| `bitset_count(3.5)` | access violation | `0` |
| `random_range("a", 10)` | `2590379343808` | `3` |
| `term_set_color("red")` (takes 2) | a garbage escape code | thread panic at `src/interp/mod.rs:8139` |
| `python_call("math", "sqrt", 16)` | access violation | `4.0` |
| `type_of(5)`, `type_of(1.5)`, `type_of(true)` | access violation | `int`, `float`, `bool` |
| `type_of` of a list / `str` / option / map | `i64` / `unknown` / `unknown` / `unknown` | `list` / `str` / `option` / `map` |
| `datetime_timestamp()` | `0` (read from source: so was `std.async`'s `now()`, which calls it) | `1797923077` |
| `datetime_format("%Y")` | empty string | `2026` |
| `datetime_now()` | `2026-12-22T09:04:02` (local time) | `2026-12-22T07:04:03Z` (UTC) |
| `env_set("K", "v")` (then `env_get` gives `v`) | `false` | `true` |
| `ffi_call_f64(h, "t_f64_three", 1, 2, 3)` (2026-12-14 binary) | `1.625` | `2.125` |
| `ffi_call_str(h, "t_str_three", 1, 2, 3)` (2026-12-14 binary) | `three-wrong` | `three-ok` |
| `ffi_call_void(h, "t_void_three", 1, 2, 3)` (2026-12-14 binary) | returned `1221`, stored `1221` | `0`, stored `321` |

In the interpreter, `term_reset()` and `term_cursor(1, 1)` wrote their escape
codes ahead of lines the program had printed before them.

Also measured natively under `IRIS_LEAK_CHECK=1`: `datetime_now()` left one
allocation live per call, and `bitset_set` 16 bytes per call (the 2026-12-14
binary leaks the same 16 bytes).

Read from source, not run: 150 runtime builtins had no checker rule and
lowering judged none of their arguments, while native code passes
each argument with its own type to a C function that reads its declared type.
Several C functions disagreed with what codegen passed: `iris_datetime_format`
took `(timestamp, fmt)` while codegen passed `fmt` alone;
`iris_datetime_timestamp` returned `int64_t` where codegen read a `double`;
`iris_http_post` took a third `content_type` that the documented
`http_post(url, body)` never supplied, so the header came from an unset
register (both backends printed the same empty response in the run above,
because the connection was refused); `iris_tensor_transpose` took
`(t, axes)` while codegen passed `(t, count, axes)`; `iris_set_add` and
`iris_set_remove` were declared to return a pointer but return nothing;
`env_set`, `exit_code`, the `term_*` builtins, `ffi_call_void` and
`rust_call_void` give back a value in IRIS, but their C functions returned
nothing, so native code read a stale register; `ffi_call_f64`, `ffi_call_str`
and `ffi_call_void` called the foreign function with its first two arguments
whatever the count, and the interpreter's `ffi_call_f64` with its first six. A
negative bit position indexed before the start of the set natively (or
shifted by a negative count), and the interpreter cast it to `usize`, so
`bitset_set(b, -1)` would grow the set until memory ran out.

**Fixed 2026-12-22.**

- **Arguments:** `runtime_builtin_params` (`src/lower/runtime_params.rs`)
  gives the parameters of 131 runtime builtins as IRIS types, taken from the
  C prototypes and checked against the interpreter's arms. The checker and
  lowering both judge a call by it: a wrong type is E0110 "this argument is
  `X`, but the parameter is `Y`", a wrong count E0109, each with a note
  "declared as `regex_find_all(pattern: str, text: str) -> list<str>`".
  Optional trailing parameters are filled in by lowering: `http_request`'s
  `body` (`""`), `bitset_new`'s `nbits` (`0`, ignored) and `read_password`'s
  `prompt` (`""`; the interpreter now prints it, as native code did).
- **`type_of(x)`** is decided when compiling, from `x`'s type, so both
  backends give the same name. Run: `i64`, `f64`, `bool`, `str`, `u8`,
  `list`, `map`, `option`, `struct`. In source (`type_of_name`), not run:
  `result`, `tuple`, `enum`, `chan`, `task`, `closure`, `weak_ref`,
  `trait_object` and the rest.
- **C runtime:** `datetime_timestamp` returns a `double`; `datetime_now` gives
  UTC ending in `Z`; `datetime_format(fmt)` formats the current UTC time;
  `http_post(url, body)` takes two arguments and sends `Content-Type:
  application/json`, as the interpreter does (read from source; no request
  to a server was run); `iris_tensor_transpose` takes the
  axis count codegen passes, and reverses the dimensions when there are none;
  `iris_set_add`/`iris_set_remove` are declared `void`; `env_set` returns
  whether the variable was set, and the `term_*` builtins, `exit_code`,
  `ffi_call_void` and `rust_call_void` return `0`; `ffi_call_f64`,
  `ffi_call_str` and `ffi_call_void` pass every argument, through 12, on both
  backends (the interpreter's `ffi_call_f64` too); a bit set's word is
  overwritten in place, as `iris_list_set` does, so `bitset_set` and
  `bitset_clear` no longer leak, and `datetime_now` returns a plain string, so
  it no longer leaks. A negative bit position is E0403 "index -1 is out of
  bounds for length N" on both backends.
- **Interpreter output order:** the `term_*` builtins and `read_password`'s
  prompt write through the same sink as `println`, so they keep their place.
- Hover text corrected to what both backends take: `bitset_new(nbits?: i64)`,
  `read_password(prompt?: str)`, `dtensor_tape(x: tensor<f32, [N]>)` (it said
  `(data, shape)`) and `python_call(module: str, func: str, arg: str)`.
- A script compared every declaration in `llvm_runtime_decls.rs` with its C
  prototype (459 of 463 have one) and every `call @iris_*` in
  `llvm_ir.rs`/`llvm_orc.rs` with its declaration. After the fixes above, the
  only difference left is `iris_effect_dispatch_or_call`'s `nargs`, passed as
  `i64` to a C `int` (the callee reads the low 32 bits).

**Verified** on both backends: `tests/test_runtime_builtin_values.iris`
(`type_of`, the datetime builtins, `std.async`'s `now()`, bit sets, `env_set`)
gives the same output, runs clean natively under `IRIS_LEAK_CHECK=1`, and a mutated
assert failed on both. Diagnostics: `tests/diagnostics/runtime_builtin_wrong_type.iris`,
`runtime_builtin_arity.iris`, `runtime_builtin_weak_ref.iris` and
`ok_runtime_builtin_optional_args.iris`; with the checker off, lowering gives
the same codes. Runtime error: `tests/runtime_errors/bitset_negative_position.iris`.
`tests/test_ffi_full.iris` now calls `f64`, `str` and `void` functions with
three arguments (`tests/fixtures/ffitest.c`); both backends give `2.125`,
`three-ok` and `321`. The `env_set` and three-argument asserts fail on the
2026-12-14 binary natively.
`iris check` on the 608 `.iris` files under `tests/`, `examples/`,
`projects/`, `benchmarks/`, `src/templates/` and `docs/`, and on 65 programs
that each bring one stdlib module, reports no error from the new rule.

**Limits:**
- `select`, `ffi_call_*`, `rust_call_*`, `tcp_connect_async`,
  `tcp_write_async` and `http_get_async` were not judged by the table at first;
  since 2026-12-23 they are (`RtSig.rest`, `RtParam::Word`; fixtures
  `ffi_call_list_arg.iris`, `select_not_a_channel.iris`). `async_any`, `type_of`
  and the `deque_*` builtins have their own rules (#160).
- `python_call` takes exactly one `str` argument. The interpreter accepted
  several of any type, but native code read only one string, so other calls
  are now E0110 or E0109.
- `datetime_format` replaces only `%Y %m %d %H %M %S` and keeps anything else
  as written, as the interpreter always did. (The C function called
  `strftime`, but never received the format, so it returned an empty string.)
- The datetime builtins are UTC on both backends; native code used local time.
- `type_of`'s names changed in the interpreter: `int` is now `i64`, `float`
  is now `f64`, and `type_of` of a generic parameter is the instantiated type.
- On Windows, native `term_clear`, `term_cursor` and `term_show_cursor` used
  the console API and printed no escape codes. Since #296 they print the same
  codes as the interpreter, except on a console older than Windows 10.
- FFI calls take at most 12 arguments on both backends; a larger call returns
  `-1`, `0.0` or `""` without calling.
- `iris_tensor_transpose` is fixed in source but **not run** natively: nothing
  in the language produces a transpose today (only the ML fusion pass and
  interpreter-level tests do).

## 162. A `unit` function could not end with a call — **FIXED**

Found 2026-12-22. Measured before the fix: `def f() -> unit { println("x") }`,
`def g() { println("y") }`, a `-> unit` function ending in `assert(n == 3)`,
and one ending in `if c { println("a") } else { println("b") }` each failed to
compile with E0202 "`f` returns `unit`, but this value is `i64`". With a `;`
after the last line they compiled. The 2026-12-14 and 2026-12-19 binaries
give the same error.

Read from source, not run: `TypeInferPass` reported it. Lowering returned the
value of the last expression (`println`'s and `assert`'s value is the `i64`
that stands for unit in IR) from a function declared `unit`, which lowers to
an empty record named `unit`. The checker never judged that last expression
for a `unit` function.

**Fixed 2026-12-22.** When a function's return type is `unit`, lowering drops
the value of its last expression, as with a `;` after it (`generics.rs`).

**Verified** on both backends: `tests/test_unit_tail_expression.iris` (calls,
`assert`, an `if` of calls, an implied `unit`) gives the same output, runs
clean natively under `IRIS_LEAK_CHECK=1`, and a mutated assert failed on both.
The 2026-12-14 binary rejects that file.

**Limits:** none left. `def f() -> unit { 5 }` is an error again (#204), and a
record with `Drop` that ends a `unit` function is dropped (#163).

## 163. A `Drop` record that is never bound is never dropped — **FIXED**

Found 2026-12-22. Measured on both backends, in this session's binary and the
2026-12-14 one: with `impl Drop for Guard` printing from `drop`,
`Guard { id: 7 };` and `make(4);` (a function returning a `Guard`) never print,
and neither does `Guard { id: 9 }` as the last line of a `unit` function.
`val g = Guard { id: 8 }`, `val _ = Guard { id: 5 }` and `val _g = ...`
each print at the end of their scope.

Read from source, not run: lowering registers a destructor only for a named
binding (`register_drop`). A discarded value gets a reference-count release,
which frees its memory but does not call `drop`.

**Fixed** 2026-12-23 (`drop_discarded_temp` in `src/lower/mod.rs`, called
from both statement paths and for a `unit` function's last line;
`src/ir/module.rs`, `src/lower/thir_expr.rs`, `src/lower/generics.rs`): a
statement's value whose type has a `Drop` impl is dropped right after the
statement when the statement made it: a record literal, or a call of one of
the program's functions or methods (not a runtime builtin, whose result may
be a value something else still holds). A `unit` function's last line is
dropped the same way, and now compiles: `make(9)` there was E0202 "`unit_tail`
returns `unit`, but this value is `Guard`" in the 2026-12-19 binary.

**Verified** on both backends, natively under `IRIS_LEAK_CHECK=1`:
`tests/test_drop_discarded_values.iris`. A record literal, a function call, a
method call and a `unit` function's last line each run `drop` at once, before
the next statement (each guard adds its id to a shared atomic, read after
every statement). `list_get(gs, 0)` as a statement does not drop the element
the list still owns. A bound value is dropped only at the end of its scope.
The 2026-12-19 binary rejects the test with the E0202 above; with that case
removed, it fails at the first assert, "literal statement was not dropped", on
both backends.

**Verified** again on both backends with the expanded test. A discarded
`if` or `when` runs `drop` for the branch taken. The test also checks a
closure, a trait method and a result unwrapped with `?`. Both runs printed
`drop total 1146`. The native run freed all 66 allocations.

**Limit.** The test does not cover a function returning a value it also
keeps elsewhere.

## 164. `assert` took a condition of any type — **FIXED**

Found 2026-12-22 by mutating corpus files and checking the LLVM they compile
to. Measured before the fix: `assert(p)` of a record and `assert("yes")`
passed `iris check`; natively the build failed in LLVM ("'%v1' defined with
type 'ptr' but expected 'i1'"), and the interpreter stopped with E0404
"CondBr condition must be bool". `assert(5)` passed natively (exit 0) and
failed interpreted. `if`, `while`, `!`, `&&` and `static_assert` already
rejected a non-`bool`.

Read from source, not run: the checker's `assert` rule typed the arguments and
then discarded the condition's type; lowering branched on whatever it got.

**Fixed 2026-12-22.** The checker requires `bool` (E0202 "a condition must be
`bool`, but this is `str`"), and `TypeInferPass` rejects any conditional
branch on another type before constant folding, so `assert(5)`, `if` and
`while` are caught with `IRIS_TYPECK=off` too.

**Verified:** the three cases above are compile errors with the checker on
and off; `tests/diagnostics/assert_condition_not_bool.iris`.

**Limits:** the message may still be any value, shown as its text:
`assert(false, 3.5)` stops with "assertion failed: 3.5" on both backends.
With the checker off the error points at the `assert` call, not the condition.

## 165. List, map and `len` builtins took any first argument — **FIXED**

Found 2026-12-22 by replacing builtin arguments in corpus files with values of
other types. Measured before the fix, each passing `iris check`:

| Call | Native | Interpreter |
|---|---|---|
| `list_push(1, 5)`, `list_get(5, 0)` | invalid LLVM | E0404 "not a list" |
| `list_len("abc")` (printed) | `0` | E0404 "list_len: not a list" |
| `len(m)` of a map with 2 entries | `6` (the map read as a string) | E0404 "StrLen on non-string" |
| `len(some("abc"))` | `6` | E0404 |
| `list_get(arr, 1)` of a `[i64; 3]` | crash, exit -2147483645 | E0404 |
| `str_len("abcd")` | undefined `@str_len` | "undefined function 'str_len'" |
| `list_len(true)`, `len(5)`, `map_get(ok(1), "k")`, result unused | `0` | `0` |

`list_remove`, `list_insert`, `list_slice` and `list_concat` were not judged
either (`list_remove(5, 0)` passed `iris check`); their results were not run.
The same held for other builtins over one kind of value:

| Call | Native | Interpreter |
|---|---|---|
| `send(xs, 4)` of a `list<i64>` | access violation | E0404 |
| `is_some((1, "t"))` | `true` | `false` |
| `is_err(true)`, `is_some(5)` | invalid LLVM | not run |
| `to_f64("2.5")`, `to_f64(some(1))` | invalid LLVM | "cannot cast to f64" |

`list_filter`, `list_map`, `list_any`, `list_all` and `list_reduce` were not
judged either (`list_filter(5, f)` passed `iris check`); their results before
the fix were not run.

Read from source, not run: the checker unified the element only when the
argument was already a list or map, and accepted anything else; `len` lowered
whatever was not a list or array as a string; `str_len` had a signature and a
checker rule but nothing lowered it.

**Fixed 2026-12-22.** Once the argument's type is known, a value of another
kind is E0110 "`list_get` takes a list, but this argument is `i64`" (a
fixed-size array is told to use `array_to_list`), in the checker for the
builtins it models and in lowering for `len`, `str_len`, `list_remove`,
`list_insert`, `list_slice`, `list_concat`, `send`, `is_some`, `is_none`,
`is_ok`, `is_err` and `to_f64`. `send` takes a channel, `is_some`/`is_none` an
option, `is_ok`/`is_err` a result, `to_f64` a number or `bool` (for a `str`
the message names `parse_f64`). An argument whose type is still
open gains no constraint from this. `len` of a map is its number of entries,
and `str_len(s)` is `len` of a `str`. `TypeInferPass` rejects a list or map
instruction on another kind, for what reaches it with the checker off.

**Verified** on both backends: `len(m)` of 2 entries is `2`, as `map_len(m)`,
and `str_len("abcd")` is `4` (`tests/test_value_text.iris`); the other calls
above are compile errors with the checker on and off (with it off,
`map_get(ok(1), "k")` fails first on the undetermined error type, E0207).
So are `list_remove("a,b,c", 0)`, `send(xs, 4)`, `is_some((1, "t"))`,
`is_err(true)`, `to_f64(some(1))`, `list_filter(5, f)` and
`list_any("abc", f)`, with the checker on and off. Fixtures:
`tests/diagnostics/list_get_not_a_list.iris`, `len_of_option.iris`,
`map_get_not_a_map.iris`, `list_remove_not_a_list.iris`,
`send_not_a_channel.iris`, `is_some_not_an_option.iris`, `to_f64_of_str.iris`.

**Limits:** `len` of a string counts bytes (`len("héllo")` is `6`). With the
checker off, a list or map instruction's error comes from `TypeInferPass` as
E0202 and points at the call; for `list_filter`, `list_map`, `list_any`,
`list_all` and `list_reduce` it names `list_len` (which they expand to) and
points at where the value was bound. With the checker off, `send` of a list
literal bound with a `list<i64>` annotation names the type `[i64; 3]`. The
other std.async channel helpers (`channel_len` and so on) still take
`chan<i64>` only (#154).

`tests/orc_trap_isolation.rs` provoked its bounds trap with `list_get` of
an unannotated `[10, 20, 30]`, a fixed array, which this fix makes a compile
error. Since 2026-12-23 that list is annotated `list<i64>`, and the test also
checks that an index in range reads `20`, so the trap it expects comes from
the bounds check. Four fuzz seeds passed fixed arrays to list builtins
(`fuzz/corpus/seed_closures`, `seed_lists`, `seed_ml_ops` and
`seed_runtime_release`). With the 2026-12-19 binary, each passed `iris check`
and then failed on both backends: natively an access violation, a hang or
invalid LLVM, and on the interpreter "not a list". Their lists are now
annotated, and all four run on both backends with the same output (`25`,
`15`, nothing, and `alpha-beta` then `3`), natively under `IRIS_LEAK_CHECK=1`.

## 166. A value's text differed between the backends — **FIXED**

Found 2026-12-22. Measured before the fix, `println(x)` or `to_str(x)`:

| Value | Native | Interpreter |
|---|---|---|
| `to_str(list(1, 2))` | `<val:6>` | `list(2 items)` |
| `println(list(1, 2))` | `[1, 2]` | `list(2 items)` |
| map | `<val:7>` | `map(1 entries)` |
| `(1, "t")` | `<val:11>` | `(1, "t")` |
| record `P { x: 1, y: "s" }` | `-160630656` (an address) | `{1, "s"}` |
| enum `C.B` | `1` | `variant(1)` |
| `[10, 20, 30]` (fixed-size array) | `<val:10>` | `[10, 20, 30]` |
| channel | `<val:-977285648>` | `<channel>` |
| `atomic_new(5)` | `<val:377843728>` | `atomic(5)` |
| `println(b)` of a `u8` | invalid LLVM | `200` |

Also natively under `IRIS_LEAK_CHECK=1`: 2000 calls of `to_str(list(i, 2))`
left 2000 objects live (also in the 2026-12-19 binary), `to_str(some(i))`
4000 (both binaries), and printing a list and an option 2000 times each, 6000.

Read from source, not run: native code had two formatters, one for `print`
(which handled lists) and one for `to_str` (which did not); neither handled
maps or tuples, and the interpreter printed counts. A record or enum carries
no names at run time natively, so `to_str` printed its pointer or tag. Native
`print` had no case for the narrow integers. A container was boxed for
`to_str` and `print`, and the box, which holds a reference to it, was never
freed.

**Fixed 2026-12-22.** One native formatter serves `to_str` and `print`, and
the interpreter gives the same text: `[1, 2]`, `["a", "b"]`, `(1, "t")`,
`{"a": 1, "b": 2}` (keys in the order of their text), nested strings quoted.
A record, enum, trait object, function, fixed-size array or handle (channel,
task, weak reference, atomic, mutex), alone or inside a container, is E0202
"this `P` value cannot be shown as text". Native `print` widens the narrow
integers. The temporary box is freed (`iris_drop_box`).

**Verified** on both backends: `tests/test_value_text.iris` (lists, maps,
tuples, options, results, f-strings, `format`, narrow integers) gives the same
output, two mutated asserts failed on both, and it runs leak-free natively;
the three loops above now leave nothing live, and a list, map and option stay
usable after being printed. Fixtures: `tests/diagnostics/show_record.iris`,
`show_enum_in_list.iris`, `ok_show_containers.iris`. Before the rule, a
temporary check over every `.iris` file in the tree found no program showing
a record, enum, list, map or tuple, so none was broken by it.

**Fixed properly** 2026-12-23 (`src/pass/derive_ops.rs`): records, choices and
fixed arrays have a text form, alone or inside any container. The pass writes
one `__iris_show__T` function per type and both backends run it, so the text
cannot differ: `P { x: 1, s: "s1", on: false }`, `M.Pair("a", 1.5)`,
`Tree.Node(1, [Tree.Leaf])`, `[1, 2, 3]`. A record or choice is named as the
program writes it, without the module prefix or the generic arguments. A value
that holds something with no text at all (a channel, a function, a trait
object) is still E0202, now naming that part.

**Limits:** a map's keys are quoted whatever their type, and ordered as
text (`{"10": "ten", "2": "two"}`), because both backends keep keys as text.
A float with no fraction shows none (`1.0` is `1`). A `char` shows as its
code (`99`), as before. The record error points at the whole `println(r)`
call, not at `r`.

## 167. String builtins gave different results on the two backends — **FIXED**

Found 2026-12-22 by running the same string probes on both backends. Measured
before the fix:

| Call | Native | Interpreter |
|---|---|---|
| `to_upper("héllo wörld")` | `HéLLO WöRLD` | `HÉLLO WÖRLD` |
| `to_lower("ÀBÇ Déf")` | `ÀbÇ déf` | `àbç déf` |
| `to_upper("straße ǆ")` | `STRAßE ǆ` | `STRASSE Ǆ` |
| `trim` of `x` between two no-break spaces (U+00A0) | unchanged, `len` 5 | `x` |
| `str_replace("abc", "", "x")` | `abc` | `xaxbxcx` |
| `str_count("aaa", "")` (also `count` in std.string) | `0` | `4` |
| `parse_i64` of `12` after a no-break space | `none` | `some(12)` |
| `parse_f64` of `1.5` before an em space (U+2003) | `none` | `some(1.5)` |
| `parse_i64` of `7` after U+0085 | `none` | `some(7)` |

Read from source, not run: native code used C's `toupper`/`tolower`, whose
result depends on the C locale, and trimmed ASCII whitespace; the interpreter
used Rust's Unicode case mapping and `str::trim`, and Rust's `replace` and
`matches`, which find an empty pattern between every character. `read_i64`
and `read_f64` trimmed their line with `str::trim` in the interpreter too;
that path was not run with Unicode spaces.

**Fixed 2026-12-22.** Both backends follow the native rules. Case conversion
changes the ASCII letters A–Z and a–z only, in the C runtime explicitly rather
than through the locale. `trim` removes space, `\t`, `\n`, `\v`, `\f` and `\r`
from both ends, and `parse_i64`, `parse_f64`, `read_i64` and `read_f64` skip
the same characters around a number. `str_replace` with an empty pattern
returns the string unchanged, and `str_count` of an empty pattern is `0`.

**Verified** on both backends: `tests/test_text_builtins_agree.iris` (case,
`trim` and `parse_i64`/`parse_f64` with a real no-break space, `str_replace`,
`str_count`, `slice` and `split` edges) prints the same; before the
interpreter fix it failed interpreted only, at the `parse_i64` assert; and a
mutated assert (`str_replace("abc", "", "x") ==
"xaxbxcx"`) failed on both. After the fix, a wider set of string probes
(`trim`, `str_replace`, `slice`, `split`, `repeat`, `contains`,
`starts_with`, `parse_i64`, `parse_f64`, and std.string's `count`,
`truncate`, `reverse_str`, `capitalize`, `pad_left`, `words`, `lines`,
`split_n`, `replace_n`, `levenshtein_distance`, `hamming_distance`) gives
identical output on both backends. Number spellings where C's `strtod` and
Rust could differ (`infinity`, `INF`, `-nan`, `1e`, `1e400`, `1e-400`, `+.5`,
`--5`, `007`) already agreed.

**Limits:** `len` and `slice` count bytes. A `slice` bound inside a character moves
to its edge, the start forward and the end back, on both backends:
`slice("héllo", 0, 2)` is `h` and `slice("héllo", 2, 4)` is `l`. Upper and lower
case, white space and `levenshtein_distance` follow Unicode since 2026-12-26.

## 168. An array where a list was expected stayed an array — **FIXED**

Found 2026-12-22 when four `fuzz/corpus` seeds that used to pass `iris check`
were rejected by the #165 rule. `[1, 2]` is a fixed-size array; the checker
let it stand for a `list<T>` ("an array literal becomes a list") but lowering
passed the array on, and list operations read it as a list. Measured with
the 2026-12-19 binary:

| Program | `iris check` | Native | Interpreter |
|---|---|---|---|
| `val ys: list<i64> = [4, 5]` then `assert(list_len(ys) == 2)` | clean | assert fails | E0404 "list_len: not a list" |
| the same `ys` then `list_map(ys, f)` or `list_any(ys, f)` | clean | crash, exit -2147483645 | E0404 |
| the same `ys` then `for y in ys` | E0207 | E0207 | E0207 |
| `total([1, 2, 3])` for `def total(xs: list<i64>)` | clean | crash, exit -2147483645 | E0404 |
| `fuzz/corpus/seed_lists.iris` (`list_sort` of `[5, 3, 1, 4, 2]`) | clean | access violation | E0404 |
| `fuzz/corpus/seed_ml_ops.iris` (`list_sum([1.0, 2.0, 3.0])`) | clean | no result after 15 s | E0404 |

Measured during the fix, at sites not yet converted: a generic
`first([42, 1])` for `first[T](xs: list<T>)` crashed natively and was
"list_get: not a list" interpreted; `b.items = [4, 5]` for a `list<i64>`
field was an access violation natively; `list_push(rows, [1, 2])` and
`list_insert(rows, 0, [1, 2])` into a `list<list<i64>>` stopped with "unbox_list
type mismatch (tag=22)" natively; `count_or()` with a default `xs: list<i64> =
[1, 2]` was "list_len: not a list" interpreted.

**Fixed 2026-12-22.** Wherever the program states a list type, an array
value with the same element type is copied into a list: an annotated binding,
an argument (also of a generic function, an extension method or a closure), a
declared result, a record field (when built or assigned), a default argument,
an `if` branch, a reassignment, and an element given to `list_push`, `push`,
`list_set`, `list_insert`, `map_set` or `xs[i] = ...`. Nested arrays become
nested lists (`list<list<i64>> = [[1, 2], [3, 4]]`). `TypeInferPass` rejects
an array stored into a list of lists, or passed for a `list<T>` parameter,
that lowering did not convert ("this is a fixed-size array `[i64; 2]`, but a
`list<i64>` is expected here; make it a list with `array_to_list` or
`list(...)`").

**Verified** on both backends: `tests/test_array_list_values.iris` (every
site above, and lists of `str` and `f64`) gives the same output, a mutated
assert fails on both, and it runs with no leak report under
`IRIS_LEAK_CHECK=1` natively. The 2026-12-19 binary rejects that test with
E0207 at the `for` loop.

**Limits:** the conversion copies: the list and the array are separate values.
Two limits went later (checked on 2026-12-26): `list_sum([1.0, 2.0])`, `some([1, 2])`
for an `option<list<i64>>`, `return ok([1, 2, 3])` and `if c { [1] } else { [2, 3] }`
where a list is wanted all work.

## 169. A fixed array read out of a container pointed into freed memory — **FIXED**

Found 2026-12-22 while converting nested arrays for #168. A fixed array of
scalars lives on the stack natively; stored in another array, a list, an
option, a tuple or a channel it is boxed, and reading it back gave the
address inside that box, which the container freed at its last use.
Measured with the 2026-12-19 binary, natively (the interpreter gave the right
values where it was run):

| Program | Native | Interpreter |
|---|---|---|
| `val a = [[1, 2], [3, 4], [5, 6]]`, `val r = a[2]`, `println(r[0] + r[1])` | `2385158471382` | `11` |
| `val t = (5, [6, 7])`, `val inner = t.1`, assert `inner[0] + inner[1] == 13` | assert fails | passes |
| `var x = unwrap(o)` of `some([1, 2])`, `x[0] = 9`, then `unwrap(o)[0] == 1` | assert fails: the write changed the option | passes |
| `val o: option<list<i64>> = some([1, 2])`, then `total(unwrap(o)) == 3` | assert fails | not run |
| `(1, [2, 3])` as `(i64, list<i64>)`, then `total(t.1) == 5` | crash (exit `0xC000…`) | not run |

Read from source, not run: `GcAnnotatePass` treats an array of scalars as a
plain value (`is_heap_ty` is false for it), so nothing kept the box alive
after the container's release; the native read returned a pointer into it.

**Fixed 2026-12-22.** Natively, reading an array of scalars out of a
container copies it to the stack (`unbox_ptr_to_result`, one place for array
elements, list elements, option and result payloads, tuple fields and
received values), as a scalar array is everywhere else.

**Verified** on both backends: the cases above, in
`tests/test_array_list_values.iris` (`check_scalar_arrays_read_back`); the
emitted LLVM for them passes `llvm-as`; no leak report under
`IRIS_LEAK_CHECK=1`.

**Limits:** as first fixed, the copy was an `alloca` at the point of the
read, and a long loop of such reads overflowed the stack (#174, fixed the
same day: the storage is now reserved once per frame).

## 170. A write into an array inside another value was lost — **FIXED**

Found 2026-12-22 while testing #169. Measured with the 2026-12-19 binary:

| Program | Native | Interpreter |
|---|---|---|
| `var a = [[1, 2], [3, 4]]`, `a[1][0] = 9`, assert `a[1][0] == 9` | assert fails | assert fails |
| `rows[0][1] = 5` for `rows: list<[i64; 2]>` | assert fails | assert fails |
| `p.a[1] = 7` for a record field `a: [i64; 2]` | passes | assert fails |

Measured during the fix, after a first version stored back one level only:
`c[1][0][1] = 60` on `[[[1, 2], [3, 4]], [[5, 6], [7, 8]]]` gave `60`
natively and `6` interpreted, because the interpreter copies every array it
reads, not only arrays of scalars.

Read from source, not run: `x[i][j] = v` read `x[i]`, which for an array of
scalars is a copy, stored into the copy, and did not store it back.

**Fixed 2026-12-22.** After a store into an array that was read out of
another value, each array on the way up is stored back into its container in
turn, up to a list (shared, so changed in place already), a variable, or a
record or tuple field, which is assigned. Each container and index on the way
is lowered once.

**Verified** on both backends: `tests/test_array_list_values.iris`
(`check_nested_writes`: `a[1][0] = 9`, `a[0][1] += 5`, writes in a loop,
`rows[0][1] = 5`, `p.a[1] = 7`, `p.a[0] += 10`, `t.1[0] = 8`, and three
levels deep through arrays, a record field and a list), with no leak report
natively; also inside a generic function.

**Verified** 2026-12-23. Assigning to an element of a temporary array with
value semantics now reports E0128. Before this change, `row()[0] = 9`
compiled on both backends and a subsequent read returned the original 3.
`tests/diagnostics/temporary_array_write.iris` and
`temporary_nested_array_write.iris` check the location for a direct call
and for a nested compound assignment through `list_get`. Bind a returned
array to a variable to edit the copy, or use `rows[i][j] = v` to update
the original. A returned list remains shared. Both cases pass on both
backends in `tests/test_array_list_values.iris`. See #213 for index effects.

## 171. A program run by `iris run` or `--emit eval` saw a `\\?\` path in `args()[0]` — **FIXED**

Found 2026-12-22 by running every project without a Rust test on both
backends. `projects/adaptive_systems_lab` stopped natively with E0407 "path
traversal or unsafe path blocked:
//?/C:/Users/you/AppData/Local/Temp/evidence.txt" and ran interpreted. It
reads a file beside its executable, using a folder made from `args()[0]`.

Read from source, not run: the driver started the built program from
`std::fs::canonicalize`'s result, which on Windows is a verbatim path
(`\\?\C:\...`); the program saw that as `args()[0]`, and the runtime sandbox
refuses the device-namespace form `//?/` on purpose.

**Fixed 2026-12-22.** `iris run` and `--emit eval` start the program from
the canonical path without the verbatim prefix (`C:\...`, and
`\\server\share\...` for `\\?\UNC\...`); a path with no ordinary form keeps
it. Unit test `verbatim_prefix_is_dropped_where_an_ordinary_path_exists`.

**Verified** with a program that prints `args()[0]` and asserts it does not
start with `\\?\` or `//?/`: the old binary printed
`\\?\C:\Users\...\iris_eval_….exe` and failed the assert; the new one
prints `C:\Users\...` under `--emit eval` and under `iris run`. Run without
arguments, `adaptive_systems_lab` no longer stops at the file read (the file
is absent beside the temporary executable, so it uses its fallback text) and
runs with no error until the 15 s limit stops it. Without arguments it is a
desktop app that waits for input, so that limit is expected; the window was
not observed.

**Limits:** a sandbox refuses a path that starts with `\\?\`, whatever it names:
write `C:\...` instead. That is deliberate, as Windows does not normalise such paths.


**Fixed properly** 2026-12-23: `args()[0]` is now the source path on both
backends under `iris run` and `--emit eval` (`runnable_path` in
`src/codegen/build.rs` passes it in `IRIS_PROGRAM_PATH`). It was the temporary
executable natively, so a program that looks for files beside `args()[0]`
looked in different folders under the two. A program built with `iris build`
still sees its own executable. **Verified** by `tests/test_program_path.iris`
on both backends; the 2026-12-19 binary fails its assert natively.

## 172. The interpreter had no HTTPS client — **FIXED**

Found 2026-12-22 by running `projects/ais_sentinel` on both backends:
natively it fetched live AIS data, interpreted it reported
`obs=offline` and `contacts=0`. Measured without the network: natively
`http_tls_available()` is `true`; interpreted it is `false`, and `http_send`
of an `https://` URL returns `err("HTTPS is unavailable on this runtime")`.
The interpreter's HTTP client speaks plain HTTP only.

**Fixed** 2026-12-23 (`src/interp/https.rs`, new; `src/interp/mod.rs`; the
`Win32_Security_Cryptography` feature of `windows-sys` in `Cargo.toml`, no new
crate, `Cargo.lock` unchanged): the interpreter fetches `https://` URLs over
rustls, already a dependency, and `http_tls_available()` is `true` there.
Trusted roots are the Windows `ROOT` certificate store on Windows, the usual
PEM bundle paths elsewhere (`/etc/ssl/certs/ca-certificates.crt` and five
others), and on every system the file named by `SSL_CERT_FILE`. Redirects
301, 302, 303, 307 and 308 are followed up to 10 times, never from `https` to
`http` (as WinHTTP does by default); 303, and 301 or 302 after a `POST`, are
followed with a `GET`. Chunked and sized bodies are decoded.

**Verified:** `tests/interp_https.rs` (2 tests) runs a local rustls server
whose certificate a test CA signed, trusted through `SSL_CERT_FILE`, and IRIS
programs on the interpreter: `http_tls_available()`, a sized body, a chunked
body with a chunk extension, a 302 redirect, a `POST` echo, a 404 with its
body, and `http_get`; and, without `SSL_CERT_FILE`, a request the client
refuses because the CA is not trusted. Changing one expected body makes the
test fail. `cargo test --lib` covers URL parsing, redirect resolution and body
decoding. Live, with `SSL_CERT_FILE` unset, so trusted through the Windows
store: `https://example.com/` gave status 200 and the page's title on the
interpreter, as natively, in three runs. A first attempt failed on both
backends during a network interruption.

**Limits:** no proxy support and no compressed bodies; at most 64 MiB of
response (more is a transport failure, status 0); 10 s when no timeout is
given; one connection per request. A redirect to `http` returns the redirect
response itself. On Windows only roots already in the local store are
trusted: Windows fetches a missing root on demand for WinHTTP (native code)
but not for this client. Only Windows was run: the Unix bundle paths are read
from source. Native HTTPS is unchanged.

## 173. Autodiff graphs that reuse values or run long: memory blow-up, stack overflows, wrong gradients — **FIXED**

Found 2026-12-22 by running every project on both backends.
`projects/grav_forge --headless-snapshot` ran natively, but interpreted its
memory grew by about 250 MB a second (4 GB after 18 s, killed by a watchdog);
in the first run, without a watchdog, it stopped with "memory allocation of 112
bytes failed" after taking the machine to its memory limit. Bisected to
`ad_step_solver`, which records 44 simulation steps on the tape and uses each
position several times per step.

Measured before the fix, a 12-line program in which `x` is used twice per step
(`x = x * 0.5 + x * 0.5`, then `backward`, `grad`):

| | 16 steps | 20 steps | 40 steps |
|---|---|---|---|
| interpreted | 1.7 GB | over 2.5 GB (killed) | — |
| native | — | — | 17 MB, gradient 1 |

Long chains (`acc = acc + w * 0.5` in a loop, then `backward`), measured:

| | before | after |
|---|---|---|
| native, 10,000 steps | right | right |
| native, 50,000 or 200,000 steps | E0408 stack overflow | right (200,000: 100000) |
| native, recording 200,000 steps with no `backward` | E0408 | runs |
| native, 200,000 separate short tapes | E0408 | right |
| interpreted, 200,000 steps | over 300 s, killed | right |
| tensor tape (`std.tensor`), 50,000 steps, native | E0408 at `tensor_ad_backward` | right (25000) |

Read from source, not run: the interpreter's tape node held its parents by
value, so every copy of a node copied its whole history and a value used twice
was stored twice, each step doubling the graph. Natively, each taped operation
reserved two small stack arrays inside the loop body that were given back only
when the function returned; `backward` walked the graph recursively, for scalar
and tensor tapes; the tensor walk checked "already visited" by scanning the
whole order (quadratic); and freeing the end of a tensor chain freed each
parent from inside its child's free.

Two further faults appeared once the stack overflows were fixed, both silent:

- a scalar graph of more than 131,072 nodes wrapped onto its own earlier nodes
  before `backward` ran: 200,000 steps gave the gradient 32768 instead of
  100000, with no error;
- a thread that made more than 131,072 `tape(...)` values got no node for the
  rest (they are never reused, since that was #48), so every later gradient was
  zero: 200,000 short tapes gave a wrong total, with no error.

**Fixed 2026-12-22.**

- **Interpreter:** a node's parents are shared, not copied, and a long chain is
  freed by a loop, not recursively. `backward` orders the graph with a loop.
- **Native code:** the two arrays a taped operation passes to the runtime are
  reserved once per function in its entry block. Both `backward` walks use a
  loop with their own stack, and the tensor walk keeps a hash set of what it
  has visited. Freeing a tensor queues the parents it frees, and the outermost
  free drains the queue.
- **Native tape limits:** the tape holds 524,288 intermediate nodes between
  `backward` calls (it was 131,072) and as many `tape(...)` values per thread,
  still allocated only when used. Going past either now stops the program with
  E0405 and says why. Each node records the generation of its parents' slots,
  so `backward` refuses a graph that wrapped onto itself instead of returning
  a wrong gradient.

The runtime's prebuilt objects were regenerated (sources hash
`550495ee6418988e`).

**Verified:**

- **`tests/test_autodiff_long_graphs.iris`** covers shared values, a 60,000-step
  chain, and shared and 50,000-step tensor graphs. It passes on both backends,
  with no leak report natively. The binary from before the fix fails it on
  both: E0408 natively, and interpreted it was killed at 2.6 GB after 6.5 s.
  A wrong expected value in each section fails on both backends.
- **`tests/autodiff_tape_chunks.rs`** has five new cases, 30/30:
  - interpreted shared values;
  - a 100,000-step chain and 200,000 leaves natively, both past the old
    ceiling;
  - a 300,000-step graph and 600,000 leaves natively, each of which must stop
    with the error.
- **`tests/tensor_autodiff_end_to_end.rs`** has one new case, 4/4, which also
  runs under ORC.
- **Other suites:** the other autodiff suites, `memory_leaks` (29/29) and
  `runtime_errors` pass.
- **`grav_forge`:** interpreted, the headless snapshot now completes in 19 s,
  and its PNG is byte-identical to the native one.

**Limits:**

- **Native ceilings:** 33,554,432 nodes per graph and as many `tape(...)` values
  per thread, about 3 GB each (524,288 until 2026-12-26). `IRIS_TAPE_NODES` sets
  lower ones. Past it, or when memory
  runs out, the program stops with E0405. A graph of 1,200,000 nodes gives the
  right gradient, measured.
- **Interpreter memory:** the interpreter keeps about 0.9 KB per node; a
  600,000-node graph peaked at 561 MB.

## 174. A fixed array read out of a container in a long loop overflowed the stack; one kept for the next pass changed — **FIXED**

Found 2026-12-22 while checking whether #169's fix shared #173's stack fault.

Measured before the fix:

- **A long loop of reads:** a loop of 400,000 passes reads arrays out of an
  outer array, a map and an option, and hands each to a function. It stopped
  natively with E0408 at `unwrap(map_get(m, "k"))`. The binary from before
  #169 ran it, so #169's fix introduced this.
- **A read kept for the next pass:** an array read with `list_get` and kept
  for the next pass of the loop (`prev = cur`) changed when the read ran
  again. Natively the result was 13 instead of 12; the interpreter gave 12,
  and the binary from before #169 also gave 13. The same loop through
  `map_get` and `unwrap`, and with array literals or a swap of two arrays,
  was right.

Read from source: #169 copied each read into an `alloca` at the read, which
a loop takes again on every pass. List reads already used storage reserved
once per frame, which every pass of the loop reuses.

**Fixed 2026-12-22.** Storage for every fixed array read out of a container is
reserved once per frame, in the function's entry block. An array that arrives
at the top of a block as a loop variable, or as a value that joins after an
`if`, is copied into storage of its own there. All incoming arrays are first
copied to a staging slot, so swapping two arrays reads both old values.

**Verified:**

- **`tests/test_array_list_values.iris`** (`check_carried_reads`: list, map
  and swap cases) passes on both backends, with no leak report natively.
- **`tests/fixed_array_loops.rs`** runs the 400,000-pass loop natively; the
  build before this fix overflowed on that program.
- **Earlier probes:** all 34 array programs from #168 to #170 give the same
  output on both backends, and their LLVM passes `llvm-as`.

**Limits:**

- **Copy cost:** every join of a fixed array copies it twice; the speed cost
  was not measured.
- **Array literals** took an `alloca` where they are written; since #212 they
  use the reserved storage too, and a 100,000-pass loop building them runs.

## 175. `dyn Trait` did not cross files, and a field of a `&mut` record could not be read — **FIXED**

Found 2026-12-22 while building `projects/quadrotor_autopilot`.

Measured before the fix:

- **`dyn Trait` across files:** a trait declared in a brought file is
  registered as `defs__Shape`, but `dyn Shape` and `impl Shape for Sq` in
  another file were looked up as `Shape` and not found.
- **Fields through `&mut`:** in `def step(s: &mut State)`, reading or writing
  `s.x` was E0124 "`&mut %State` has no fields: only records do", on both
  backends.

**Fixed 2026-12-22.** A trait name is resolved the way a type name is: as
written, then through the file's `bring` prefixes, then by a unique
`*__Name` match; an `impl` of a brought trait is pointed at that one trait. A
field of a `&mut` record reads through the reference, and `s.x = v`,
`s.x += v` and nested writes store back through it.

**Verified** on both backends: `tests/test_dyn_trait_across_files.iris` (with
the support module `tests/dyn_shapes_module.iris`: a `dyn` record field, a
local impl, `list<dyn Shape>`, a generic bound) and
`tests/test_mut_ref_record_fields.iris` (reads, `+=`, a nested write, a push
through a field, passing the reference on).

**Verified 2026-12-23.** When two brought files declared `Measure`, the
compiler used the first import for `dyn Measure`. Reversing the imports
changed which assignments compiled. Both orders now give E0108 and suggest
`dyn left.Measure` or `dyn right.Measure`. Both backends dispatched the two
qualified types independently in local bindings and record fields. A local
trait declaration still takes precedence. These cases cover `dyn` types
in file imports (`tests/multi_file_mangling.rs`).

## 176. Writes were lost when `&mut x` was passed to a by-value parameter — **FIXED**

Found 2026-12-22. `def set(c: Counter) { c.n = 5 }` called as `set(&mut c)`
compiles; the callee receives a copy, so `c.n` is unchanged afterwards. The
reference is read as a value where the parameter is not `&mut`.

A list is shared, so `list_set` through such a parameter is seen by the
caller, and `projects/ais_sentinel/pilot.iris` relies on that. Refusing the
call would break it; a warning is the likely fix and has not been written.

**Fixed** 2026-12-23 (`check_mut_ref_args` in `src/lower/typeck.rs`; method
declarations recorded in `CURRENT_METHOD_ASTS`, `src/lower/mod.rs`): `&mut x`
passed to a parameter taken by value is error E0101 when the callee assigns
to that parameter (`c = ..`, `c.n = ..`, `c.n += ..`): "`set` changes `c`, but
takes it by value: the change is lost". The parameter's declaration is
labelled when it is in the same file, and the help reads "declare `c` as
`&mut` so the change reaches the caller, or pass the value without `&mut`".
Functions, generic functions, and methods of records and traits are checked.
A callee that only changes what the value shares (`list_push(c.items, ..)`,
`c.items[0] = ..`) is still accepted, since the caller sees those changes:
std.ui passes `&mut tree` to by-value `UiTree` parameters, and
`projects/ais_sentinel/pilot.iris` relies on it too. A first version that
refused every such call rejected about 80 files of the corpus, std.ui among
them.

**Verified** with `iris check`: `set(&mut c)` (writes `c.n`),
`c.bump_by(&mut d)` (a method writing `other.n += ..`) and a generic
`reset(&mut k, 4)` (`x = v`) are each E0101; `push_item(&mut c)` (a list push
and an index write) and `push_one(&mut xs)` compile. Diagnostics fixtures
`mut_ref_to_value_param.iris` and `mut_ref_to_value_method_param.iris`, and
`ok_mut_ref_shared_list_by_value.iris`, which also runs and gives 8 on both
backends. A full `iris check` sweep of the corpus rejects no file newly.

**Fixed properly** 2026-12-23 (`src/lower/lost_writes.rs`): the checker records
what every body does with each parameter as it checks it, and judges the calls
once all bodies are known, so a change made anywhere down the chain is
reported: "`relay` passes `c` on to `set`, which changes it, but takes it by
value". Scopes are followed, so a local of the same name is no longer confused
with the parameter. Aliases (`val r = &mut c`), closures, methods (the receiver
included), `dyn Trait` methods, generic functions and named arguments are all
covered.

**Verified** with `iris check`: 14 programs that lose a write are each E0101
(direct, through one and two relays, through a `&mut` parameter read as a
value, an alias, a closure, a method, a receiver, a shadowing local, a named
argument, an array and a generic), and 9 that must stay accepted compile, among
them `measure(c)` (a working copy), `with_n(c, 3)` (a record rebuilt and
returned) and `digits(n)` (a counter). Fixtures
`mut_ref_relayed_by_value.iris`, `mut_ref_param_read_as_value.iris`,
`mut_ref_to_value_closure_param.iris` and `ok_mut_ref_relay_shapes.iris`. A
full `iris check` sweep of the corpus rejects no file newly.

**Verified** 2026-12-23. For a relay that calls a function parameter,
the checker follows named functions, local aliases and closure literals
supplied at the call site. If the relay takes a copy, E0101 points to
`relay(&mut c, set)`. If it borrows `c` correctly but passes a copy to
`set`, E0101 points to the inner call. The four
`tests/diagnostics/mut_ref_callback_*.iris` fixtures cover these cases.
`ok_mut_ref_callbacks.iris` uses the same relay with a reader and a
working copy, then mutates the original through a borrowed parameter.
Both backends printed `callback counter 2`.

**Limits.** This check needs a known callback at the call site. It does
not trace arbitrary runtime choices, multiple levels of callback forwarding,
or `ffi_call`. See #211 for type errors through `&mut`. A list is shared, so a
by-value parameter that was lent `&mut xs` can keep the list: both owners then
see each other's changes. A value whose type implements `Drop` cannot be taken
this way (E0507).

## 177. A borrowed choice with tag-only variants could not be copied out — **FIXED**

Found 2026-12-22. Reading a payload-free choice (`Phase.Aborted`) out of a
shared borrow was E0507 "cannot move out of a borrow", although such a value
is copied. **Fixed:** the borrow checker treats a choice whose variants carry
no payload as a plain copy.

**Verified** on both backends: `tests/test_borrow_copy_choice_payload.iris`.

**Fixed properly** 2026-12-23: a part taken out of a borrowed value is
borrowed too, so giving it away is E0507 "cannot move `s` (type `str`) out of
shared borrow `&s`". Payloads, record fields, tuple elements and list elements
are covered at any depth, in `when`, `if let` and `while let`.

**Verified** on both backends:
`tests/diagnostics/payload_moved_out_of_borrow.iris` and
`ok_payload_cloned_out_of_borrow.iris` (`.clone()`, a copied number and a
borrowed read all compile). Two corpus programs relied on the old behaviour
and now say `.clone()`:
`projects/autonomous_deep_space_probe/supervisor.iris` and
`projects/terra_pulse/gui.iris`.

## 178. A tag-only choice read out of a container was miscompiled natively — **FIXED**

Found 2026-12-22. A payload-free choice value taken out of a list, map,
option, result, tuple or record field compared wrong natively: the boxed tag
was compared as if it were an immediate one. The interpreter was right.
Separately, the JIT failed on a choice comparison because `iris_enum_eq` was
not declared for it.

**Fixed:** a choice unboxed from a container goes through
`iris_enum_from_box`, which turns a boxed tag back into an immediate one, and
both runtime functions are declared in the runtime header.

**Verified** on both backends: `tests/test_choice_values_in_containers.iris`
(list index, `list_get`, `for`, `list_pop`, `map_get`, result, option, tuple,
record field, variant payload, channel).

## 179. Moving a field out and writing it back (`s.f = step(s.f)`) was a move error — **FIXED**

Found 2026-12-22. `s.f = step(s.f)` moves `s.f` and then writes it; the write
rebuilt the record by reading every field, including the moved one, so it was
E0382. **Fixed:** a write is refused only when a place containing it was
moved, and rebuilding the record reads only the fields it keeps.

**Verified** on both backends: `tests/test_field_move_reinit.iris`.

**Fixed properly** 2026-12-23: an assignment to a part records a write of
exactly that part (`begin_part_write`), and the records it rebuilds on the way
up record nothing, so the other fields are carried over rather than read.
`val k = o.inner.xs` followed by `o.inner.tag = "z"`, `o.k = 5` and
`o.pair.1 = 6` all compile and run.

**Verified** on both backends: `tests/test_part_writes_after_move.iris`
(5 asserts, three levels deep).

## 180. `list(a, b)` of different records was not a `list<dyn Trait>` — **FIXED**

Found 2026-12-22. `val shapes: list<dyn Shape> = list(Sq { .. }, Rect { .. })`
was rejected with the checker on. With it off, native code crashed with an
access violation and the interpreter failed with "DynCall on non-trait-object".

**Fixed:** the expected `list<dyn Trait>` (from an annotation, a `return`, a
function's last expression or an outer list) reaches the `list(...)` call,
and each element is made a trait object.

**Verified** on both backends: `tests/test_dyn_list_literals.iris`. Fixtures:
`dyn_list_literal_missing_impl.iris` (E0108: an element whose type does not
implement the trait) and `mixed_list_without_dyn.iris` (E0202: mixed records
with no `dyn` expected).

## 181. `1e3` was not a number, and doc comments broke impls, fields and variants — **FIXED**

Found 2026-12-22.

- **Exponent literals:** `1e3` and `1e-12` (no fraction) were not read as
  float literals. **Fixed:** an exponent makes a float literal.
  **Verified** on both backends: `tests/test_exponent_literals.iris`; the lexer
  unit test `lex_exponent_without_fraction`; the editor grammar matches them.
- **Doc comments:** `///` before a method in an `impl` or `trait`, before a
  record field or before a choice variant was a parse error. **Fixed:** they
  are attached to methods and skipped before fields and variants. **Tested:**
  the parser unit test `parse_doc_comments_on_fields_and_variants`; the
  formatter keeps them.

## 182. `.clone()` in a brought file broke name resolution — **FIXED**

Found 2026-12-22. After `.clone()` of a choice in a brought file, a bare
`Op` in another file resolved to the generated `__iris_clone__...__Op`
helper, which won the longest-suffix match. The earlier binary failed too.
**Fixed:** generated `__iris_` names are never candidates for a name the
program wrote.

**Verified** on both backends: `tests/test_clone_across_brings.iris` (with
`clone_ops_defs.iris` and `clone_ops_mid.iris`).

## 183. Record field defaults were not type-checked — **FIXED**

Found 2026-12-22. `record P { x: f64 = 0 }` compiled to invalid LLVM
("integer/byte constant must have integer/byte type"), and an empty `list()`
default had no element type. **Fixed:** each default is checked against its
field's type. `x: f64 = 0` is now E0202; `xs: list<i64> = list()` takes its
element type from the field.

**Verified** on both backends: `tests/test_field_default_types.iris`; fixture
`field_default_int_for_float.iris` (E0202).

**Fixed properly** 2026-12-23: a generic record's defaults are checked against
the declared field types with its type parameters in scope. Before,
`record Box[T] { item: T, n: i64 = "x" }` compiled and `b.n` printed the
text's address natively (`2041000820672`) and `x` interpreted; it is now
E0202 "this field is `i64`, but the value is `str`"
(`tests/diagnostics/generic_record_default_type.iris`), while a default that
uses the parameter (`xs: list<T> = list()`) still compiles and runs on both
backends.

## 184. A choice whose payloads are types from a brought file was rejected — **FIXED**

Found 2026-12-22. With `choice Op { Un(Kind, i64) }` and `Kind` from a
brought file, `Op.Un(Kind.Neg, 0)` was rejected: "this argument is `Kind`,
but the parameter is `Kind`". The payload kept the name as written while the
brought type is registered as `defs__Kind`. **Fixed:** payload types are
resolved the way record field types are.

**Verified** on both backends: `tests/test_choice_payload_across_files.iris`
(with `choice_payload_defs.iris`: records, copy records, lists and options of
brought types as payloads); a `diagnostic_quality.rs` test checks that a
payload of the wrong brought type is still E0110.

## 185. Every type of one brought file was accepted as every other — **FIXED**

Found 2026-12-22 while fixing #184. Two names that share a module prefix
(`defs__Kind`, `defs__Other`) were treated as one type, so
`val k: Kind = Other.One` across files compiled. **Fixed:** two names are
loosely equal only when they are the same generic record or instances of it.

**Verified:** the `diagnostic_quality.rs` test from #184 gives E0110 naming
both types; the check sweep over every `.iris` file accepted no new program
and rejected none it accepted before.

## 186. A value bound by a pattern in a loop and moved was "already moved" on the next pass — **FIXED**

Found 2026-12-22. In a loop, `when check(i) { err(c) => list_push(out, c), .. }`
was E0382: the move of the last pass's `c` was carried round the loop to the
next pass's `c`. **Fixed:** a pattern binding of a fresh value starts a new
value on every pass. A binding taken out of a named value
(`if let some(c) = maybe`) still aliases it, and its moves still carry over.

**Verified** on both backends: `tests/test_loop_pattern_moves.iris` (`when`
over a result and `if let` over an option, in `for` and `while` loops).

## 187. `continue` in a `for ... in` loop never advanced; a labelled tuple loop was E0123 — **FIXED**

Found 2026-12-22: a headless test of `projects/jit_superoptimizer` timed out.

Measured before the fix:

- **`continue` in a foreach:** `for x in xs { if .. { continue } .. }` went
  back to the same element forever, on both backends. Range loops were right.
- **Tuple loops:** in `for (a, b) in pairs`, `continue` skipped the index
  increment the same way, and `continue outer` / `break outer` naming the
  loop were E0123 "no loop labelled".

**Fixed:** `continue` in a foreach advances the index, and the tuple-pattern
loop increments its index before the body and keeps its label.

**Verified** on native, the interpreter and the JIT:
`tests/test_foreach_continue.iris` (nested loops, labelled `continue outer`,
bytes of a `str`, records, `continue` then `break`, tuple loops with labelled
`continue` and `break`). The earlier binary times out on it; an assert
changed to a wrong value fails on both backends.

## 188. Line charts ignored their x values and had no y scale — **FIXED**

Found 2026-12-22 in the superoptimizer's cost chart. `ChartSeries.xs` was
ignored: points were spaced evenly whatever their x, so uneven steps were
drawn as even ones. The plot showed no values, so it could not be read.

**Fixed** in `std.ui_layout`: points are placed by `xs` when it has one value
per point and its values are not all equal (otherwise evenly, as before), and
a chart that is not a sparkline labels its top and bottom with the series'
maximum and minimum.

**Verified:** `tests/ui_chart_points.rs` runs the placement function on both
backends for uneven, unordered, missing and single-point x values; with the
`xs` branch disabled it fails. `tests/test_std_ui_core.iris`,
`test_std_ui_host.iris` and `test_std_ui_components.iris` pass on both
backends.

**Since 2026-12-27** a line chart has axes: grid lines at round values (0, 20,
40, or 0.75M, 1.00M), x values under the plot, and `x_label` for their name.
Whole numbers get no ticks between them, fewer ticks are drawn where there is
less room, and a very small chart has none. The area under a line reaches the
bottom of the plot. A NaN is left out. `tests/ui_chart_points.rs` checks the
values for 400 random ranges on both backends.

## 189. Nested patterns inside payloads — **FIXED**

On 2026-12-22, payload patterns accepted only a name or `_`. The first
change replaced a generic "expected `)`" error with a suggestion to use
a guard.

**Verified 2026-12-23.** `tests/test_nested_patterns.iris` passes on both
backends, including `Op.Bin(Kind.Add, a, b)`, `ok(some(7))`, nested records
and lists, and fallthrough after a false guard. For a missing case inside
`some(...)`, E0210 highlights the nested pattern `Op.Leaf(x)` and names
the uncovered variant `Op.Text`. The diagnostic fixture is
`tests/diagnostics/nested_pattern_missing_case.iris`.

## 190. The checker gave a method's copied `self` the type `self` — **FIXED**

Found 2026-12-22 in `projects/mission_intelligence`. In
`impl Rng { def gauss(self) -> f64 { .. self.next() .. } }`, the checker typed
`self` as a type named `self`, so a value computed from it was rejected as
the wrong type for the method's result. **Fixed:** in an impl,
`self`, `&self` and `&mut self` take the impl's type before the method is
checked (blanket generic impls are left as they were).

**Verified:** the reduced program runs on both backends (the earlier binary
rejected it); the check sweep over every `.iris` file rejected nothing new.

## 191. `&Kind.Variant` of a payload-free variant was "cannot find `Kind`" — **FIXED**

Found 2026-12-22. `cost(&Action.Charge)` was E0100 "cannot find `Action` in
this scope", with the checker on and off and in the earlier binary;
`&Action.Observe(5)` worked. The borrow looked for a variable named `Action`.
**Fixed:** a path whose first name is not a local (`Kind.Variant`,
`module.CONST`, a constant) is borrowed as a value.

**Verified** on both backends: `tests/test_mut_borrow_places.iris`
(`borrowed_variants`: variants with and without payloads, a constant).

## 192. `for x in [1, 2, 3]` did not compile — **FIXED**

Found 2026-12-22. A `for` over an array literal or a `[T; N]` value was E0207
"nothing in the program determines the type of this `for`'s loop variable",
in this and the earlier binary, even for `[1, 4]`. Loop lowering handled
lists and `str` only. **Fixed:** a fixed array is iterated as a list of its
elements.

**Verified** on both backends: `tests/test_mut_borrow_places.iris`
(`arrays_in_for`: integers, strings, records, choices).

**Limits:** the loop copies the array into a list once, before it starts.

## 193. `f(&mut h.n)` left `h.n` unchanged — **FIXED**

Found 2026-12-22. Lending a part of a variable lent a copy:

- `bump(&mut h.n)`, `bump(&mut h.inner.v)`, `bump(&mut t.0)`,
  `bump(&mut xs[0])` (array) and `bump(&mut ys[1])` (list) all left the place
  unchanged, silently, on both backends and in the earlier binary.
  `bump(&mut x)` of a whole variable was right.

**Fixed:** the cell lent to the callee is copied back into the place when
the call returns, as the assignment `place = value` the program could have
written. A loop that lends a part of a variable carries that variable.

**Verified** on native (with the leak check), the interpreter and the JIT:
`tests/test_mut_borrow_places.iris` (`lent_fields`, `lent_elements`: str and
integer fields, nested fields, tuple elements, array and list elements, a
nested array, a swap of two fields, lending inside `while`, `for`, `if` and a
`when` arm). The earlier binary rejects or miscomputes it; an assert changed
to a wrong value fails on both backends.

**Limits** (each refused with a message, never silent):

- **Copy, not alias:** the callee changes its own cell; the place changes
  when the call returns. Only a callee that could reach the same place another
  way would see the difference, which the borrow checker refuses for locals.
- **A field of an element**, `&mut rows[i].n`, and **an index with effects**,
  `&mut xs[next()]`, were E0128 here; both work since #213.
- **A reference that goes further:** `val r = &mut h.n` is another name for the
  field since 2026-12-26. Returning it, or putting it in a list, is E0128.

`add(&mut e.n, add(&mut e.hits, 5))` was refused here and works now.

## 194. Calling a `self: &mut T` method crashed — **FIXED**

Found 2026-12-22. `c.tick()` with `def tick(self: &mut Counter)` passed the
record where the method expected a reference: natively an access violation,
interpreted "CellLoad on non-mut-cell". The binary from the start of the day
refused the method body with E0124 instead (fields through `&mut` were added
by #175); no test or project used such a method.

**Fixed:** the receiver of a `self: &mut T` method is lent as `&mut c` would
be: a variable is kept in a cell, a part of a variable is copied back as in
#193, `self` inside another `&mut self` method is passed on, and a temporary
(`fresh().tick()`) gets a cell of its own whose changes are dropped.

**Verified** on native (with the leak check), the interpreter and the JIT:
`tests/test_mut_borrow_places.iris` (`mut_self_methods`: a variable, a method
calling another on `self`, a loop, a tuple element, a list element, a
temporary).

**Limits:** which methods take `self: &mut` is decided by method name across
the program. A receiver of another type's method with the same name is also
kept in a cell, which is correct but slightly slower.

## 195. A `when` or `if` with a `unit` call in one arm and `{}` in another did not build natively — **FIXED**

Found 2026-12-22. `when op { Op.Inc => note(), Op.Skip => {} }` and
`if c { note() } else { }`, where `note` returns `unit`, failed the native
build with invalid LLVM ("integer/byte constant must have integer/byte type")
in this and the earlier binary. The interpreter ran them. A call to a `unit`
function gave a `unit` value and an empty arm gave the `0` that stands for
unit; the join mixed the two. **Fixed:** at a join where the arms are only
these two kinds, every arm passes the `0`.

**Verified** on both backends: `tests/test_mut_borrow_places.iris`
(`unit_arms`) and probes covering choice, option, result and integer `when`
and both orders of `if`/`else`.

## 196. `iris fmt` gave a different result when run a second time — **FIXED**

Found 2026-12-22 while formatting the new projects. `iris fmt --check` still
reported changes straight after `iris fmt`, in three shapes:

- A `when` arm with a short pattern and a long body: the first run split
  `err(v)` over three lines and the second joined it again. `handle` arms
  have the same shape.
- A short type before a long initializer: `val fixed: list<SimEmitter> =
  list(...)` became `list<` / `SimEmitter` / `>`, then whole again
  (`projects/rf_emitter_tracker/sim.iris`).
- A `//` comment after `|` in an or-pattern moved to the end of the arm. The
  first run also split the pattern and the second joined it.

**Cause:** the printer measures what follows a group on its line as if every
later group stayed flat. So a long arm body or initializer broke the short
group before it; once the body was broken, the next run measured less and
kept the short group whole. The standard rule (Prettier's) measures only up
to a later group's first possible break. Applying it to every group regressed
another layout: a long function signature broke `option<T>` instead of its
parameters.

**Fixed** for the shapes that broke:
- An arm's pattern and guard, and a type's generic arguments, stay on one
  line when they take at most half the line width and hold no comment.
- A comment after `|` keeps its place, and the next alternative starts a new
  line.

**Verified:**
- Unit tests for each shape are in `src/formatter/mod.rs`.
- The corpus idempotence test now also covers `projects/` and `benchmarks/`
  (796 files across the repo). With the fix disabled, it fails on
  `rf_emitter_tracker/sim.iris` and `jit_superoptimizer/rewrite.iris`.
- Formatting changed no program's behaviour in this check: after formatting,
  `mission_intelligence` and `jit_superoptimizer` pass their selftests on both
  backends and their app tests, and their snapshots are byte-identical to the
  ones from before formatting.

**Limit:** a pattern or type wider than half the line, or one holding a
comment, is still laid out by the old rule, so the first shape can recur for
those. None of the 796 files has one.

## 197. A spawned worker answering requests in rounds deadlocked natively — **FIXED**

Found 2026-12-22 while building `projects/continuous_background_learning`.
The program was a `spawn`ed worker that receives a request and sends an
answer, more than once, with the spawning thread waiting for each answer.
Natively it hung (E0302, no result after the timeout) in this binary and in
the release binary from before this session. The interpreter ran it. One
round trip worked, and so did two requests sent before the first answer was
read.

**Cause:** `spawn` queues a job for a fixed pool of worker threads. A thread
waiting in `recv` "helped" by running a queued job itself, to stop nested
waits from using up the pool. The spawning thread reached `recv` before any
worker had taken the job, so it ran the worker inline. The worker then waited
for the next request, which only the spawning thread could send.

**Fixed** in `src/runtime/iris_runtime.c`:
- A thread about to wait no longer runs a queued job. When queued jobs
  outnumber the idle workers, it starts one more worker instead.
- Running a job inline is left only as the fallback once the pool reaches 256
  workers.
- The prebuilt runtime objects were regenerated.

**Verified:**
- `tests/test_spawn_request_response.iris` covers straight-line rounds, a
  worker loop exchanging records, and two workers relayed through main. It
  passes natively with `IRIS_LEAK_CHECK=1` and on the interpreter, and a
  wrong assert fails on both.
- A chain of 100 nested spawns, each waiting on the next, still completes.
  So does a chain of 400, past the cap, as it did before the fix.
- These suites pass: `async_await`, `channels_channel_send_recv_and_spawn`,
  `spawn_capture_regression`, `stdlib_async_task_group`, `test_select`,
  `memory_leaks`, `native_sandbox_limits` and `ui_pool_runtime_stability`.
  So do the 15 `.iris` concurrency tests run natively.

**Limits:**
- With 256 workers waiting, a thread that waits still runs a queued job itself.

**Two limits lifted on 2026-12-26** (`tests/cases/ending_early.txt`): a worker
that is one too many ends after two seconds without a job, and
`task_group_join` no longer runs a queued job, which could wait for the joining
thread itself.

## 198. The interpreter called a failed `unwrap_err` an unsupported feature — **FIXED**

Found 2026-12-23 while checking a mutant of
`projects/continuous_background_learning/selftest.iris`. Calling
`unwrap_err` on an `ok` stops the program on both backends with exit code
101, but the reports differed:
- natively: `error[E0406]: program panicked: unwrap_err called on ok`;
- interpreted: `error[E0405]: not yet supported — result_unwrap_err called on ok`.

The interpreter's version presented a program error as a missing feature.

**Fixed** in `src/interp/mod.rs`: the interpreter now raises a panic with the
native message. The other interpreter errors marked "not supported" were
checked; none of them is a program error.

**Verified:** `tests/runtime_errors/unwrap_err_on_ok.iris` and
`unwrap_on_err.iris` are new. `tests/runtime_errors.rs` requires the same
code, message and position from both backends, and passes with them. Before
the fix, the first fixture gave E0405 on the interpreter and E0406 natively.

**Fixed properly** 2026-12-23: both backends now say
`unwrap_err called on ok: 7`, as `unwrap` on an `err` already showed the
error.

## 199. A function named like a builtin took over that builtin inside every brought module — **FIXED**

Found 2026-12-23 while writing `projects/artificial_life_ecosystem`, whose
`world.iris` defines `split` (a creature splitting in two). Its view brings
`std.ui_studio`, whose own modules call the builtin `split(text, sep)`, and
the program stopped compiling. Since #15 a program's own function wins over
a builtin of the same name, but the compiler applied that everywhere,
including inside brought modules, the standard library's among them. Two
results, measured with the binary from before this session:
- with a different signature, any program that brought such a module failed with an error inside it: a program defining `split(a, b, c)` and bringing std.json gets E0110 at `<stdlib>/json.iris:104`;
- with the builtin's own signature, the module silently called the program's function: with `def to_upper(s: str) -> str { "#" }` in the program, std.string's `capitalize("meadow")` returned `"#eadow"`.

**Fixed** in the three places a bare name is resolved: the checker
(`src/lower/typeck.rs`), the HIR builder (`src/hir/build.rs`) and lowering
(`src/lower/mod.rs`, `calls.rs`). Inside a brought module a builtin's name
now means the builtin, unless the module itself or a module it brings
defines that name. Each module's own brings are recorded when it is merged
(`AstModule::module_brings`, `record_module_brings` in `src/compiler.rs`
and `src/lib.rs`). Code lifted out of a module's function (closures,
closures inside closures, `par for` bodies, and in the same way handlers
and `spawn` bodies) counts as that function's module. The program's own
file is unchanged: its definitions still win there (#15).

**Verified:**
- `tests/test_builtin_name_in_module.iris` (new) defines `split`, `len` and `to_upper` and brings std.json and std.string. It passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter. The binary from before the fix rejects it with E0110.
- Two new tests in `tests/module_system_file_brings_stdlib_brings_visibility_transitive_circular.rs`:
  - a module that defines `split` is seen by a module that brings it, and not by one that does not;
  - a program's `split` is not seen by a module's closure, nested closure or `par for` body, while the program's own closure still sees it.
- **Mutants:**
  - with the new check disabled, the first test fails and the corpus file gives E0110;
  - with closures not attributed to their module, the second test fails at all three call sites.
- `iris check` over every `.iris` file in the repository (756 files) rejects no file that it accepted before. `typeck_agreement`, `diagnostic_quality`, `module_system`, `multi_module_interactions`, `runtime_errors`, `stdlib` (89) and three other stdlib suites pass.

**Limits:**
- Only builtin names are scoped this way. A module still sees every other function of the program by its bare name, as before.
- Inline `mod` blocks are not recorded, so code inside them should resolve builtin names as it did before the fix. This comes from reading the code; it was not run.

**Verified 2026-12-23.** On both backends, the handler and worker in
`tests/fixtures/module_effects.iris` used the builtins despite the importing
program's definitions. The handler returned `"ABC"` and the worker counted
three fields (`tests/test_builtin_name_in_module.iris`).

That check exposed an extra native retain of a string returned by an IRIS
handler. The caller now takes ownership of the handler's result directly.
In `tests/memory_leaks.rs`, `handler_results_transfer_one_owned_reference`
exercises plain returns, resumed values and returned arguments. Before the
fix, 48 allocations remained live after 16 iterations. The native leak check
now reports 96 allocations, 96 frees and zero retained bytes.

## 200. Storing a choice parameter into a list with `list_set` crashed native code — **FIXED**

Found 2026-12-23 while writing `projects/search_rescue_drone`. Its area
builder stores a `Terrain` parameter into a list of cells in a loop. Native
code stopped with an access violation (exit `0xC0000005`); the interpreter
ran it correctly.

A choice value without a payload is an immediate tag in native code: a
small number passed where a pointer would be. `iris_list_set` in
`src/runtime/iris_runtime.c` began by reading the stored value's `tag`, and
reading a tag from such a value faults. A function short enough to be
inlined took another path, so two stores in a function worked and three did
not.

**Fixed:** `iris_list_set` checks for an immediate tag before reading one,
and stores such a value as it is, as `iris_list_push` already did. The
prebuilt runtime objects were regenerated (`sources.hash` `f05a38765e805cbd`).

**Verified:** `tests/test_choice_param_into_list.iris` (new) stores choice
values into lists in plain and nested loops and overwrites stored ones. It
passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter. The
binary from before this session crashes on it, and so does this build with
only the check removed. `list_insert`, `list_push` and `map_set` were run
natively with a choice parameter in the same way and work.

**Limits:** the other runtime functions were searched for the same unguarded
read only by its text (`->tag == val->tag`); the two other matches handle
integer-only maps and atomics, which never hold a choice value.

## 201. Options and results did not compare by value — **FIXED**

Found 2026-12-23 while checking #200: `map_get(m, k) == some(Mark.Nought)`
stopped the interpreter with `E0404: unsupported binop CmpEq on OptionVal`.
Measured with one program on both backends:
- the interpreter rejected every `==` and `!=` between two options or two results;
- native code compared options by value, but results by address: `ok(1) == ok(1)` was **false**;
- `==` on a record with a `result` field failed to compile natively (E0300).

**Fixed:** the runtime has `iris_result_eq` (same side and equal value, as
`iris_option_eq`), native code calls it for results and for result fields of
records, and the interpreter compares options and results by value
(`src/interp/mod.rs`, `src/codegen/llvm_ir.rs`, `llvm_runtime_decls.rs`).

**Verified:** `tests/test_option_result_equality.iris` (new) compares options
of numbers, strings and choices, results on both sides, and records holding
both. It passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter,
with the same output. With the three fixes removed, the native run fails its
`ok1 == ok1b` assert and the interpreter stops with E0404.

**Verified 2026-12-23.** The same test now compares lists and maps containing
options and results on both backends. It checks equal values built separately,
different map insertion orders, changed payloads and changed variants.
`tests/test_derived_text_and_equality.iris` also passed on both backends,
including equality and inequality of tuples.

## 202. A line starting with `(` after a field access became a method call — **FIXED**

Found 2026-12-23 while writing `projects/autonomous_organism`: `x = r.action`
followed by a line `(7, 2)` was parsed as the method call `r.action(7, 2)`,
which then stopped the compiler with `E0900: internal compiler error: no
signature registered for Step__action`. Measured with four small programs:
`x = r.f`, `val y = r.f` and `x += r.f` followed by a `(` line all failed. After
a plain name (`x = y`), a `(` that starts a line already began a new expression
(the statement-separator rule of 2026-10-20).

**Fixed:** `parse_postfix_dot` (`src/parser/parse.rs`) applies the same rule
after `.name`: a `(` at the start of a line begins a new expression.

**Verified:** the unit test `line_start_paren_after_field_access_is_a_new_expression`
checks that the assigned value is a field access and the next line a tuple, and
that `r` then `.scaled(2)` on the next line is still a method call.
`tests/test_paren_line_after_field.iris` (new) covers a tuple after a field
assignment, a compound assignment in an `if` branch and a `val` binding, and
checks that a same-line method call, a method chain split across lines and
`Phase.Found(7)` still work. It passes natively (with `IRIS_LEAK_CHECK=1`) and
on the interpreter, with the same output. The binary from before the fix
rejects it.

**Limits:** a call whose `(` is put on the next line, `r.method` and then
`(args)`, is now a field access followed by a tuple, as it already was after a
plain name.

## 203. `std.ais` model variances went negative, and the autopilot quietly took action 0 — **FIXED**

Found 2026-12-23 while tuning `projects/autonomous_organism`, whose autopilot
sometimes rested while overheating. `linear_model_update` (recursive least
squares with forgetting) let rounding make the covariance matrix P
asymmetric. `linear_model_variance` then returned negative values, so the
exploration term `sqrt(variance)` was NaN, every score in `viability_choose`
was NaN, no action was chosen (-1), and `autopilot_step` took action 0.
Measured on the organism (the learner, seeds 1 to 20, before its energy
weight was tuned): 3998 negative variances and 319 hours with no action
chosen; 0 of 20 alive, mean life 755 hours. With the fix: 0 and 0; 1 of 20
alive, mean life 1057 hours.

**Fixed** (`src/stdlib/ais.iris`): after each update P is replaced by the
mean of itself and its transpose, and `linear_model_variance` returns 0 for
whatever rounding leaves below 0.

**Verified:** `tests/test_ais_model_variance.iris` (new) makes 1500 updates
with forgetting 0.95 on a 3-variable, 5-action plant. It asserts that no
variance is negative, that P stays exactly symmetric, that an action is chosen
at every step, and that a prediction lands within 0.05. It passes natively
(with `IRIS_LEAK_CHECK=1`) and on the interpreter, with the same output. With
the old module swapped in and rebuilt, it counts 2802 negative variances,
83670 asymmetric entries and 69 steps without an action, and fails. All 12
`tests/test_ais_*.iris` pass on both backends with the same output.

**Limit lifted on 2026-12-26:** symmetrising did not keep P positive. The update is
made to a root of P now (Potter's method), so P stays a covariance, and only the
rounding of one sum can still leave a variance below 0, which counts as 0.


**The silent fallback is fixed** 2026-12-23: when no action can be chosen,
`autopilot_step`'s `reason` starts "undecided: " and names why (there are no
actions, no action is permitted, or no predicted outcome is a number), and the
runtime's state is "undecided" rather than "active" or "protecting".
`safety_resolve` tells no proposal (`-1`) from a refused one: the verdict's
rule is then "undecided", and the audit line reads "no action was chosen, took
0" instead of "forbade -1". **Verified** on both backends:
`tests/test_ais_undecided.iris`.

## 204. A `unit` function ending in a plain value compiled again — **FIXED**

Found 2026-12-23 by the full `cargo test` run:
`parse_lower::test_parse_error_on_missing_return_type` failed because
`def no_ret(x: f32) { x }` compiled. The fix for #162 dropped the last value
of every function declared `unit`. #162 listed this as a limit ("`def f() ->
unit { 5 }` also compiles now") but did not check the existing tests, one of
which requires the error. The 2026-12-19 binary rejects it with E0202
"`no_ret` returns `unit`, but this value is `f32`".

**Fixed** (`src/lower/generics.rs`): the last value of a `unit` function is
dropped only when it runs for its effect or is itself `unit`. An expression
runs for its effect when it is a call, method call, macro, `raise`, `await`,
`()` or `f()?`, or an `if`, `when`, block or `try`/`catch` whose every
branch ends that way or with no value. Any other value is returned, and
E0202 reports it as before #162.

**Verified** on both backends: `def no_ret(x: f32) { x }` and
`def no_ret(x: i64) { x }` are E0202 again (`--emit ir`, `run`, `iris check`
and `IRIS_FORCE_INTERP=1`). `tests/test_unit_tail_expression.iris` (#162's
calls, `assert`, an `if` of calls and an implied `unit`) still passes,
natively under `IRIS_LEAK_CHECK=1` and on the interpreter. `iris check` of
all 764 `.iris` files rejects no file the previous sweep accepted.
`parse_lower` passes 15 of 15, and the 2026-12-23 run of the related
suites (the corpus, `typeck_agreement`, `diagnostic_quality`,
`memory_leaks`, the catalog programs and 499 library unit tests) passed.

**Fixed properly** 2026-12-23: a function that returns nothing and ends with a
call of one of the program's own functions that gives a value back is E0202
"`f` returns nothing, so the `i64` that `compute` gives back is lost", with the
fix "end the line with `;` to call it for its effect". Judged on the checker's
types, so `println(..)` and `assert(..)` are unaffected, and each branch of an
`if` or `when` is judged on its own.

**Verified** on both backends: `tests/diagnostics/unit_tail_value_lost.iris`
and `ok_unit_tail_for_effect.iris`. One corpus file ended a `unit` function
with a call whose value it dropped (`tests/test_drop_discarded_values.iris`),
and now says `;`.

## 205. `&mut r` of a `&mut T` binding gave a `&mut T`, so `**pp = 99` was refused — **FIXED**

Found 2026-12-23 by the full `cargo test` run:
`deref_writeback::deref_writeback_locals_branches_loops_and_projections_parity`
failed. `val pp: &mut &mut i64 = &mut p1` followed by `**pp = 99` was E0128
"cannot assign through `*expr` of type `i64`" on both backends, and passing
`&mut p1` to a parameter `&mut &mut i64` was E0101 "expected `&mut &mut
i64`, found `&mut i64`". The 2026-12-19 binary runs both and prints `99`.
The cause was the fix for #194. So that `self.other()` inside a
`self: &mut T` method passes `self` on, a binding that is already `&mut T`
was no longer kept in a cell, and that applied to `&mut name` as well as to
method receivers. `&mut p1` then lent `p1`'s target instead of `p1`. The same
change made `g(&mut x)` compile, with `x: &mut i64` and `g` taking `&mut i64`,
where the 2026-12-19 binary gives E0101 "expected `&mut i64`, found `&mut
&mut i64`".

**Fixed** (`src/lower/rebound.rs`, `src/lower/mod.rs`): lowering records the
two kinds of lending apart. A variable lent by `&mut name` is kept in a cell
whatever its type. One lent only as the receiver of a `self: &mut T` method
is kept in a cell unless it is already a `&mut T`, which is passed on (#194).

**Verified** on both backends: `**pp = 99`, `val q: &mut i64 = *pp; *q = 99`,
and a function taking `&mut &mut i64` that writes `**pp` each print `99`.
`g(&mut x)` above is E0101 again, as in the 2026-12-19 binary.
`tests/test_mut_borrow_places.iris` (#194's receivers: a variable, a method
calling another on `self`, a loop, a tuple element, a list element, a
temporary) still passes, natively under `IRIS_LEAK_CHECK=1` and on the
interpreter. The `iris check` sweep above found no newly rejected file.
`deref_writeback` passes 8 of 8, and the borrow, ownership and mutable
binding suites pass.

**Limit lifted on 2026-12-26:** `g(&mut x)` with `x: &mut i64` passes `x` on
where `g` takes a `&mut i64`, a mutable slice or a generic `&mut T`. Everywhere
else `&mut x` is a `&mut &mut i64`, as above.

## 206. A record's method lost to a free function of the same name — **FIXED**

Found 2026-12-23 while testing #163. With `impl Maker { def make(self: &Maker,
k: i64) -> i64 .. }` and a free `def make(id: i64)`, `m.make(5)` called the free
function with `m` as `id`: E0109 "`make` takes 1 argument but 2 were given" on
both backends, and in the 2026-12-19 binary. Lowering tried an extension
method (a free function whose first parameter takes the receiver) before the
receiver's own methods.

**Fixed** (`receiver_has_own_method` in `src/lower/mod.rs`, used there and in
`src/lower/calls.rs`): a free function is tried as an extension method only
when the receiver has no method of that name, its own or a trait's (for a
record, a `dyn Trait`, or a `&mut` of either).

**Verified** on both backends, natively under `IRIS_LEAK_CHECK=1`:
`tests/test_method_beats_free_function.iris`. Inherent and trait methods win
over free functions of the same names, through `dyn` too, while `21.scale()`
and `"abcd".area()` still reach the free functions as extension methods. The
2026-12-19 binary fails it with the E0109 above.
`tests/test_extension_methods.iris` passes on both backends.

## 207. An error inside an f-string pointed at line 1 — **FIXED**

Found 2026-12-23. An error in an interpolated expression (`f"name is {name}"`
after `name` was moved) was reported at 1:1, and so was a wrong type
ascription `{x:Str}`, whose suggested fix ("use `str`") would have edited
line 1. Each expression was parsed from the f-string's text with no position
in the file.

**Fixed** (`src/parser/lexer.rs`, `src/parser/parse.rs`): the lexer keeps an
f-string's escapes as written, so the parser knows where each `{..}` sits in
the file; each expression and type ascription is parsed at that offset, and
the escapes are decoded afterwards in the text and in the expressions.

**Verified:** E0382 is reported at the `name` inside the braces (diagnostics
fixture `fstring_moved_value_span.iris`, 9:24), and the ascription error at
the ascription, with a suggestion that edits it. A program with escapes in
the text and in expressions (`join(xs, \", \")`), multi-byte characters, a
multi-line f-string and an empty one prints the same natively and
interpreted as the 2026-12-19 binary does natively; the 2026-12-19
interpreter failed on it ("str_join: expected list<str>").

**Limits:** the f-string token keeps its shape, and the editor's language
server (`src/lsp.rs`) was neither changed nor run against this.

## 208. Array literals where trait objects or lists were expected — **FIXED**

Found 2026-12-23 while writing the test for #206. With `trait Shape`
implemented by `Square` and `Circle`, measured on both backends:

- `val shapes: list<dyn Shape> = [Square { side: 3 }]` was an array
  `[Square; 1]`: `list_len` and `list_push` refused it (E0202), and
  `list_get(shapes, 0).area()` was E0117 "`i64` has no method `area`". The
  2026-12-19 binary accepted the binding and `list_len`, and crashed (access
  violation) when the value was pushed to or passed as a `list<dyn Shape>`.
  The refusal came from #168, which converts an array to a list only for the
  same element type.
- A mixed literal, `[Square {..}, Circle {..}]`, was E0202 "this element is
  `Circle`, but the others are `Square`" wherever a `list<dyn Shape>` was
  expected (2026-12-19 too).
- `[[1], [2, 3]]` as a `list<list<i64>>` was E0202, the inner lengths
  differing (2026-12-19 too).
- An array literal ending a function declared `-> list<i64>` was E0202
  "`nums` returns `list<i64>`, but this value is `[i64; 3]`" (2026-12-19 too).
- A record method's arguments were not converted. An array for a
  `list<i64>` parameter was E0202, and the 2026-12-19 binary crashed natively.
  A record for a `dyn Shape` parameter failed natively ("dynamic call to
  `area` on a value that is not a trait object") and interpreted (E0404), in
  both binaries.
- `some([1, 2])` for an `option<list<i64>>`, `(1, [2, 3])` for an
  `(i64, list<i64>)` and `send(ch, [4, 5])` on a `chan<list<i64>>` kept the
  array, so `push` on the value taken out was E0202. `typeck_agreement` counted
  these three places in `tests/test_array_list_values.iris` as disagreements
  between the checker and lowering, under its 99.9% bar.

**Fixed** (`src/lower/typeck.rs`, `src/lower/mod.rs`, `src/lower/thir_expr.rs`,
`src/lower/calls.rs`, `src/lower/generics.rs`): the checker records, by the
literal's span, what the program asks of an array literal: an annotation, a
record field, a function's or a method's parameter, a returned value, a
block's last line, a pushed or sent value, and the inside of `some`, `ok`,
`err` and tuples. Where a list is asked for, the literal is typed as a list
and lowering copies it into one at once. Where the element type is a trait
object or a list, each element is checked against it rather than against the
others, and lowering converts each (a record to `dyn Trait`, an inner literal
to a list). A record method's arguments are converted as a function's are.

**Verified** on both backends, natively under `IRIS_LEAK_CHECK=1`:
`tests/test_dyn_list_literals.iris` covers each case above, plus a nested
`list<list<dyn Shape>>`, a literal pushed onto a `list<list<i64>>`, and a
`[dyn Shape; 2]` that stays an array. `typeck_agreement` now finds no
disagreement in `tests/test_array_list_values.iris`. Two
altered expected values each make it fail on both backends, and the
2026-12-19 binary rejects it. A record that does not implement the trait is
still E0108 "'Plain' does not implement trait 'Shape'", and an unannotated
mixed literal is still E0202.

**Fixed properly** 2026-12-23: a literal whose elements are different records
sharing exactly one of the program's traits is a list of that trait's objects
with nothing stated (`common_trait`); where more than one trait fits them all,
the error says which to annotate. A generic function's parameter types now
reach its arguments, so `total([Square {..}, Circle {..}], k)` for
`xs: list<dyn Shape>` compiles.

**Verified** on both backends: `tests/test_inferred_trait_objects.iris`
(fixed arrays, `list(..)`, a generic parameter and nested lists) and
`tests/diagnostics/ambiguous_trait_literal.iris`.

## 209. Programs the move checker rejected — **FIXED (in the programs)**

Found 2026-12-23 by the `iris check` sweep of the corpus. With move checking
on by default (`docs/memory-management.md`), these were rejected by the
current binary and the 2026-12-19 one: `projects/autonomous_service`,
`projects/day_trader` (strategy policy `v1.iris` and the `rogue_yolo_bot`
candidate), `projects/self_evolving_scanner` (`recon.iris`, `scanner.iris`,
`test_recon.iris`, `test_recon_live.iris`), `projects/ui_gallery`,
`tools/pcap_hunt.iris`, the `quicksort` and `spectral_norm` benchmarks, and the
fuzz seeds `seed_methods.iris` and `seed_traits.iris`. Each passed a string or
record by value and then used it again.

**Fixed** in the programs, not the compiler. Read-only parameters take `&T`;
a caller's owned value is lent automatically, so most call sites are
unchanged. Parameters changed in place take `&mut T`, with `&mut x` at the
call. Strings stored in more than one record are `.clone()`d, and
`seed_methods.iris`'s `Vec2` is a `copy record`.

**Verified:** each passes `iris check`, and a sweep of 766 files rejects none
of them. Same output on both backends: `test_recon.iris` ("all offline
assertions passed"), both fuzz seeds, `quicksort` (interpreted with
`--max-steps 500000000`), `autonomous_service` (41 lines), and `pcap_hunt`,
which now asserts its report (6 packets, 760 bytes, the five attacks in
order). `spectral_norm` ran natively only (1274224152, leak check clean).
day_trader's `test_governed_risk_constitution_blocks_rogue_trader` passes
natively: the rogue candidate compiles, passes the first four gates and is
refused by `safety_constitution`, as its audit log records.

**Verified** with `iris test projects/ui_gallery/main.iris` on both backends.
The two headless tests check particle counts, draw commands, line wrapping,
headlines and menu hit areas.

**Verified 2026-12-23**, the three that needed the network or the banner
server: `test_recon.iris` passes its offline assertions; `test_recon_live.iris`
passes against the loopback banner server in HTTP mode (`BANNER_MODE=http`,
port 19580) -- the version fingerprint, the rejection of an injection-shaped
target, and the OS heuristics; and `dns_enum.iris` enumerates `example.com`
through the system resolver (7 queries, 0 errors, records returned).

**Limits.** The interactive gallery window was not exercised by these tests.
`scanner.iris` runs until it is stopped, so it is checked but not run to
completion.

## 210. Tools that print conclusions they do not compute — **FIXED**

Found 2026-12-23 while adding asserts to the programs in `tools/` that had
none. Each program below was rerun in Python, operation for operation, and
the IRIS output matched it on both backends; the problem is what the
programs print, not the compiler.

- `tools/crunch/wind_tunnel.iris` was not a Lattice Boltzmann solver as its
  header said: it had no streaming step, so no cell ever exchanged anything
  with another, and it kept 5 of the 9 D2Q9 directions with weights summing to
  8/9, so density was not conserved. It printed "Stable vortex detachment
  observed behind trailing edge" without computing a wake. **Rewritten**
  2026-12-23 as a real D2Q9 solver: BGK collision, streaming, half-way
  bounce-back and a body force, periodic along x. It first checks itself
  against the exact profile of a force-driven channel (largest error 0.147% of
  the peak, asserted below 1%), then runs the flow past a cylinder and prints
  only measured quantities: mean speed 0.0962, Reynolds number 17.3, drag
  0.16813, lift 0, backflow behind the cylinder (-0.00159), and mass kept to
  4e-14. It asserts mass conservation, that the flow and the drag follow the
  force, and that the wake stays symmetric. At this Reynolds number the wake is
  a closed pair of eddies, and no vortex street is claimed.
- `tools/crunch/galaxy_sim.iris` printed "Gravitational Equilibrium Reached":
  kinetic energy rises from 5116 to 82353 and the two cores end 129 apart,
  having started 33 apart. **Fixed:** it prints both separations and both
  energies and says what the run does not establish ("Energy is not tracked,
  the softening length is fixed, and no relaxation criterion is evaluated:
  neither a merger nor an equilibrium is established by this run"), and
  asserts that the cores do move apart and the energy does rise.
- `tools/crunch/three_body.iris` printed that a star "achieved gravitational
  slingshot escape velocity" and that the others "formed an eccentric bound
  binary pair". Neither was computed: it compared speeds, and whether a star
  is leaving is a question about energy. **Fixed:** it computes each star's
  kinetic energy minus what binds it to the other two (-0.058, -0.655, 0.758,
  so one of three is above zero at the final step) and prints that with the
  drift beside it: "Total energy drifted by -212.7% over the run, so this
  classification is what the integration produced, not the physical outcome:
  at dt = 0.001 the closest pass (0.0115 apart) is not resolved."
- `tools/human_problems/amp_biophysics.iris` printed "Therapeutic Status:
  VERIFIED VIABLE LEAD" and "Perfect 3.6-residue cationic stripe" as fixed
  text, computing only the charge (+5) and mean hydrophobicity (-0.069).
  **Fixed:** it computes the hydrophobic moment on an ideal helix (100 degrees
  per residue, Eisenberg 1982) -- 0.674, matching an independent Python
  calculation to 15 digits, which is the "stripe" the old text asserted -- and
  prints "No membrane, toxicity or activity model was run: this is a sequence
  calculation, not a therapeutic assessment." The charge line now says only
  that +5 is within the range of known membrane-active peptides.
- `tools/human_problems/genomic_alignment.iris` aligned one synthetic pair
  100 times while its header and banner spoke of patient biopsies and
  oncogenes. **Fixed:** the header says the sequences are generated from the
  loop index and that no mutation is located, the banner reads
  "Needleman-Wunsch alignment kernel (synthetic sequences)", and the line
  reads "Aligned the same synthetic 120 x 120 pair 100 times".

**Asserted now** (both backends, natively under `IRIS_LEAK_CHECK=1`; an
altered expected value fails): what each model does compute, checked against
the Python reruns. Galaxy and three-body: momentum is conserved (and the
three-body centre of mass), and the epoch values and encounter counts match.
The two epidemic models: the six compartments still sum to the population,
and the death counts and the best policy match. Alignment: the score is -90.
Peptide: the charge and hydrophobicity.

**Verified** 2026-12-23: all five programs run with the same output on both
backends, natively under `IRIS_LEAK_CHECK=1` with no leak. `wind_tunnel`'s
five printed numbers match an independent Python solver to every digit shown,
and `amp_biophysics`'s moment matches a Python calculation; the galaxy and
three-body figures were already checked against the Python reruns.

**Limits:** `galaxy_sim` and `three_body` still integrate without controlling
energy -- the three-body drift of -213% is printed rather than repaired, and a
shorter step would be needed to resolve the close pass. `wind_tunnel` is a
single-relaxation-time solver with a fixed body force, checked against channel
flow rather than against measured drag coefficients.

## 211. A type error through `&mut` went unreported, and a field of a `&mut` record took any value — **FIXED**

Found 2026-12-23 while rewriting #176. The checker compared a `&mut T`
loosely, so a value used through one was never judged. Measured before the
fix, on both backends: `def f(c: &mut C) { c.n = "xyz" }` for an `i64` field
compiled, and the program then printed the text's address natively
(`1479370407745`) and stopped interpreted with "unsupported binop Add on Str
and I64"; `val s: str = c.n` compiled too. An argument was already caught,
because lowering judges those itself.

**Fixed** (`behind_mut`, `infer_value` and `resolve_value` in
`src/lower/typeck.rs`): a value read or written through a `&mut` is judged as
the `T` it refers to, at every use -- assignments, arguments, operands, fields,
elements, conditions, `when` scrutinees and builtins. What a `&mut T`
parameter borrows must still be exactly a `T`, which is lowering's E0101
("expected `&mut i64`, found `&mut bool`"); the checker now reports that with
the same code instead of a plain mismatch.

**Verified** on both backends: `tests/diagnostics/mut_field_wrong_type.iris`
(E0202) and `ok_mut_ref_relay_shapes.iris`, with 11 probes covering reads,
arguments, assignments and scalars through `&mut` and `&`.

**Limit:** a generic function is judged for each type that the program uses it
with, also through `&mut T`. One that is never called is not judged.

## 212. A fixed array was shared rather than copied, and one returned from a function pointed into its dead frame — **FIXED**

Found 2026-12-23 while checking `[T; N]` after #169 and #170. A fixed array is
a value, but it was passed and stored by address. Measured on both backends
with the 2026-12-19 binary:

| Program (expected) | Native | Interpreter |
|---|---|---|
| `f(a)` writing `a[0]`, a by-value `[i64; 3]` parameter (caller unchanged) | changed the caller's array | the write was lost |
| `change(&mut a, 9)` then `a[0]` (`9`) | 9 | 1: every write through `&mut [T; N]` was lost |
| `var b = a`, `b[0] = 9`, then `a[0]` (`1`) | 9 | 9 |
| `C { n: 1, a: a }`, then `a[0] = 9`, then `c.a[0]` (`1`) | 9 | 1 |
| `d = c.clone()`, `d.a[0] = 9`, then `c.a[0]` (`1`) | 9 | 1 |
| an array built in a function, returned, read after other calls (`6`) | garbage (`-1`) | 6 |
| `S[0] = 4` for `var S: [i64; 3]`, then `S[0]` (`4`) | 4 | 1 |

Read from source: the interpreter's `ArrayStore` wrote into a copy and never
stored it back through the cell it came from; natively an array was a pointer,
so two names shared one, a record field held the caller's array, and a
function returned the address of its own frame.

**Fixed** 2026-12-23:

- **Lowering** gives an array storage of its own wherever it gains another
  owner: a binding, an assignment, a record or state field, `.clone()`, a
  by-value parameter of a function or closure that writes into it, and `&mut`
  of a part. The new `IrInstr::ArrayCopy` does it (printer, serialiser, both
  backends and the passes).
- **Natively** a record field and a state variable of type `[T; N]` hold the
  array itself (`llvm_storage_type`), copied in and out; a function that gives
  one back returns a block the caller copies and frees; and a read that cannot
  escape points into its owner instead of copying (`find_array_views`), so
  `c.a[i]` in a loop is still a single load.
- **Interpreted**, a write through an array read from a cell stores back into
  that cell, as it does natively.

**Verified** on both backends, with the same output:
`tests/test_array_values.iris` (27 asserts: by-value parameters, `&mut`,
slices, generics, closures, methods, records, `.clone()`, arrays of arrays
three deep, tuples, program state, a `dyn Trait` method, `await`, returned and
escaping arrays, and an array kept across passes of a loop) -- natively under
`IRIS_LEAK_CHECK=1` with no leak. The 2026-12-19 binary does not compile that
test (it refuses some of its shapes), so the table above comes from separate
small programs. Arrays of records and of `str` are copied too: writing to an
element, or to a field of an element, of a `.clone()` leaves the original
unchanged, in a variable, in a record field and in a by-value parameter (8
programs). A 100,000-pass loop building array literals still runs, and `iris
check` of the whole corpus rejects no file it accepted before.

**Limits:** the copy is per assignment, so passing a large array by value
copies it each time; pass `&mut` or `&` to avoid that.

## 213. A field of a list or array element could not be assigned, and an index with effects was refused — **FIXED**

Found 2026-12-23. `rows[i].n = v` was E0128 "cannot assign to this field: it
must belong to a variable", and `f(&mut xs[next()])` was E0128 "cannot lend
this element with `&mut`: its index has effects" (#193's limit).

**Fixed:** an assignment to a part of an element stores the rebuilt value back
into its container, through any depth; an index that has effects is computed
once into a name the statement then uses (`pin_indices`).

**Verified** on both backends: `tests/test_element_field_writes.iris` (8
asserts, counting how often an index runs) and the rewritten fixture
`tests/diagnostics/mut_borrow_element_field.iris`.

**Limits:** the index is computed before the value, so `xs[i()].n = j()` runs
`i` first. See #170 for the diagnostic on temporary arrays.

## 214. A brought module's definition won over the program's own — **FIXED**

Found 2026-12-23 while testing modules. With `bring "lib.iris"` and a `def
area` in both files, calls in the program ran the module's: `area(4)` printed
`1004` instead of `-4`, on both backends and on the 2026-12-19 binary. A
record and a choice of the same name were taken from the module too: the
2026-12-19 binary answers a program's own `Mode.Slow` with E0122
"`own_definition_module__Mode` has no variant `Slow`". A constant of the same
name was already the program's own.

**Fixed** (`names_own_item`, `resolve_unqualified_name`,
`resolve_brought_name`, `resolve_known_name`): a bare name in the program's own
file means the program's own definition when it has one; a brought name is
still reached through the module's qualifier (`lib.area(4)`). Code inside a
brought module still resolves to what that module brings.

**Verified** on both backends: `tests/test_own_definition_wins.iris`, with
`tests/own_definition_module.iris`, checks a function, a record, a choice, a
constant and `std.math`'s `lerp`, the module's `area` through its qualifier,
and that the module's own code still uses its own definitions. In separate
programs, `std.math`'s `gcd` loses to the program's own too, and handlers, `spawn`, `par for` and methods inside a brought module still reach
that module's own definitions (a four-file probe, and
`tests/test_builtin_name_scope.iris`).

## 215. Program state holding a record or a list was never released — **FIXED**

Found 2026-12-23 while leak-checking the array tests. `var KEPT: C = C { n: 1 }`
left the record live at exit: `IRIS_LEAK_CHECK=1` reported
`raw_bytes_live=8 rc_live=1` on this binary and on the 2026-12-19 one. A state
variable holding a scalar or a fixed array was already clean.

**Fixed:** every entry wrapper now calls a generated `__iris_state_dtor` after
the program returns, which releases each state variable the runtime
reference-counts and clears it.

**Verified** natively: the program above and `tests/test_array_values.iris`
(which keeps a record in state) report no leak; both did before the fix.

**Limits:** state is released after `main` returns, not on `exit(n)` or a
panic, which end the process at once.

## 216. Formats in f-strings were read and ignored — **FIXED**

Found 2026-12-23. `f"{x:.2f}"` printed `1.23456`, `f"{n:>5}"` printed `42` and
`f"{x:8.2f}"` printed every digit: anything after the `:` that did not look
like a type was dropped, on both backends and on the 2026-12-19 binary. Six
corpus files relied on the formats, among them `tools/crunch/three_body.iris`
(`{energy_drift * 100.0:.3f}`) and `projects/navier_stokes/cavity_flow.iris`.
Anything else left after the expression was dropped too, so `f"{a b}"` printed
`a`.

**Fixed** (`FormatSpec` in `src/parser/parse.rs`, `iris_fmt_fixed` and
`iris_fmt_pad` in the runtime and the interpreter): the parser reads
`[< ^ >][0][width][.digits][f|d]` and builds the call that formats the value. A
width with no alignment puts a number to the right and anything else to the
left, as Python does. Text left after the expression is a parse error
("expected `}` after the expression"), and a format it cannot read says what
it does understand.

**Verified** on both backends, with the same output:
`tests/test_fstring_formats.iris` (21 asserts: decimals, widths, both
alignments, centring, zero-filling with a sign, characters outside ASCII,
expressions, fields, and a type after the colon). `iris check` of the six
corpus files that use formats is clean. `str_pad_left` and `str_pad_right`
counted bytes, so text outside ASCII was padded short natively; both now count
characters, as the interpreter does.

## 217. A wildcard arm did not cover `some` or `ok` — **FIXED**

Found 2026-12-23 while adding nested patterns. `when o { none => a, _ => b }`
gave `0` for a `some` value instead of `b`, and the same for `ok` in a `when`
on a result: the lowering looked for a `some` or `ok` arm by name only, and
used its "no arm" default when it found none. On both backends, and on the
2026-12-19 binary.

**Fixed:** a wildcard arm stands in for a missing `some` or `ok` arm, as it
already did for `none` and `err`.

**Verified** on both backends: all four shapes give the other arm's value
(`tests/test_nested_patterns.iris` reaches them through nested patterns).

## 218. `drop` never ran for most values that own a record with `impl Drop` — **FIXED**

Found 2026-12-24. Only a record bound directly to a name was dropped. One kept
in a list, a map, a field, an option, a result, a tuple, a choice or a trait
object, and a temporary, never was; on both backends and on the 2026-12-19
binary. The memory was freed, so the leak check said nothing. A record made in
an `if` branch was refused with E0900.

**Fixed** (`src/pass/owned_drops.rs`): each value is dropped once, where its
last owner ends, in the order the owners are declared, last first. Three rules
came with it, because the old behaviour would now drop too early:

- Assigning, `send` and pushing move a value that owns something, as a call
  already did. Using it afterwards is E0382; `.clone()` keeps both.
- Moving a field out of a record with `impl Drop` is E0509: its `drop` still
  needs the field.
- A closure or task that outlives a value it borrows is E0597. Kept in a list,
  a record or program state, it keeps what it owns alive.

**Verified** on both backends, with the leak check: `tests/test_drop_owned_values.iris`
and the 209 programs of `tests/cases/drop_order.txt` and `borrows_and_moves.txt`.

**Limits:** `drop` does not run for a value left in a channel, a mutex or a
task that is never awaited or is cancelled, nor for program state when the
program ends. That is by design: `drop` is placed when the program is compiled,
and who lets go of a channel last is only known while it runs. The memory is
given back. Take out what must be dropped, `while chan_len(ch) > 0 { recv(ch) }`.

## 219. A name declared in a block replaced the outer one for good — **FIXED**

Found 2026-12-24. `val g = 1; { val g = "x" }; println(g + 1)` used the inner
`g` after the block, in loops and branches too, and a `for` loop removed an
outer variable of the loop variable's name. `brk` in `tests/cases/scopes.txt`
printed `100 100 7 50` for `100 21 21 22`. On both backends and on the
2026-12-19 binary.

**Fixed:** a block's names end with it. Assignments to an outer variable still
reach it. **Verified** on both backends: `tests/test_shadowing_in_blocks.iris`.

## 220. `defer` ran where it was not reached, or not at all — **FIXED**

Found 2026-12-24. A `defer` in a branch ran even when the branch was not taken;
one in a loop, a block or a closure never ran; and one before a later `val` of
the same name saw the later value. On both backends and on the 2026-12-19 binary.

**Fixed:** a `defer` runs when the block it is written in ends, however it ends
(`return`, `break`, `continue`, `?`), and only if it was reached; in a loop, on
every pass. **This changes programs** with a `defer` inside a block: it used to
be described as running when the function returns. **Verified** on both
backends: `tests/test_defer_scopes.iris`.

## 221. Assignments on a path that may not run were lost or refused — **FIXED**

Found 2026-12-24. Assigning an outer variable inside `try` or `catch`, on the
right of `&&` or `||`, in the default of `??` or in a `while` condition gave
E0900, "undefined value", or the wrong value. `t == 1 && { t = 6; true }` with
`t = 0` left `t` at 6. The default of `??` was evaluated even when it was not
needed, and a `?` in a `catch` body went back to that same `catch`.

**Fixed:** these paths are lowered as branches. **Verified** on both backends:
`tests/test_writes_on_every_path.iris`.

## 222. A `dyn` method call whose result is not used never ran — **FIXED**

Found 2026-12-24. `shape.log()` on a `dyn Trait` was removed as dead code when
nothing used what it returned, on both backends and on the 2026-12-19 binary.

**Fixed:** a call through a trait object counts as having effects. **Verified**
on both backends: `tests/test_dyn_values.iris`.

## 223. Patterns matched the wrong arm, and missing cases were accepted — **FIXED**

Found 2026-12-24. Among the wrong results, all without an error: a bare variant
inside a record matched every variant; `[1, ..]` did not test the `1`; `some(none)`
printed `some(25966)`; an assignment in a guard was lost. A `when` without an arm
for the value gave 0.

**Fixed** (`src/parser/patterns.rs`, `src/lower/patterns.rs`,
`src/lower/coverage.rs`): one lowering for all patterns, on both backends.

- A `when` must cover every value, E0210, and the message names one that is
  missing. This closes what #54 left open.
- An `if` used as a value needs an `else` (E0119).
- Also accepted now: negative numbers, characters and float ranges, constants,
  `|` patterns that bind the same names, record and tuple patterns in `if let`,
  `while let` and `val`, and list patterns on arrays. `val some(x) = ..` stops
  with E0406 when the value is not `some`.
- An unknown capitalised name as a whole arm is E0100. It was a new variable,
  so a misspelt constant matched everything.

**Verified** on both backends: `tests/test_pattern_forms.iris` and the 105
programs of `tests/cases/patterns.txt`. **Limit:** for a `when` on a wide tuple
with very many arms, the check may stop early; it then asks for a `_` arm.

## 224. Branches with values of different types printed pointers or crashed — **FIXED**

Found 2026-12-24. Where a `dyn Trait` was wanted, the conversion was missing in
nested branches, `try`, `??`, closures and branches that never run:
`A1999686336192` for `A1 Z9`. An `option<A>` or `list<A>` passed as
`option<dyn N>` or `list<dyn N>` was an access violation natively and E0404
interpreted.

**Fixed:** each branch converts its own value. Branches of two record types
become the one trait both implement; with none, or several, it is E0208. A
container of records is not a container of trait objects (E0110); a literal is
converted. Branches whose value is not used may differ in type.

**Verified** on both backends: 47 programs in `tests/cases/branches.txt`.
**Limit lifted on 2026-12-26:** a list or branch may mix a *generic* record with
another type, or two instances of one, without a type written. An element taken
out of a list of such records still needs it: `[boxes[0], Dot { n: 1 }]`.

## 225. Calls written with a dot misplaced or dropped arguments — **FIXED**

Found 2026-12-24. `P { n: 1 }.m(2, z = 3)` ignored the name; missing and extra
arguments read garbage; defaults of a method were E0900; a method and a
function of one name were mixed up between files. The value before the dot was
evaluated twice when the call was an extension function: `mk(1).look()` ran
`mk` twice, and `1.one().one().one()` made 7 calls for 3.

**Fixed** (`src/lower/placed.rs`, `src/lower/dotted.rs`): one placement of
arguments for functions, methods, both backends and the checker. A method can
also be called as a function, `m(p, 2)`. **Verified** on both backends:
`tests/dotted_calls.rs`, 125 programs in `tests/cases/dotted_calls.txt` and
`receivers.txt`. **Limits:** named arguments are evaluated in the order of the
parameters; an extension function that takes `&mut` is called `(&mut p).f()`.

## 226. A brought file's names were looked up in the wrong file — **FIXED**

Found 2026-12-24. A brought file that used a name the program also had could
get the program's: its constants, functions and records, and the parameters of
its own functions. `l_param` printed `6 8 8 2 6` for `2 2 2 2 3`. Private items
were usable by writing the file's name, `plib.hidden(1)`.

**Fixed:** a file's own definitions come first in that file. A private item is
E0100 (E0111 for a type) however it is written, in an inline `mod` too.
**This refuses programs** that reached private items; the message says to add
`pub`. `DataFrame`, `MinHeap`, `Table` and `Set` in the standard library were
private although their functions return them, and are now `pub`.

**Verified** on both backends: 67 programs in `tests/cases/names_across_files.txt`.

**Two limits lifted on 2026-12-26** (`tests/names_of_two_files.rs`):

- When two brought files export one name, the bare name is still the first
  file's, and the compiler says so once per name (**W0006**). Write `a.area` or
  `b.area` to choose.
- A brought file could use the program's items, and those of files it does not
  bring, by their bare names. That is E0100 now. **This refuses programs** that
  relied on it: bring the item's file, or pass the item as an argument.

## 227. An `impl` was not compared with its trait — **FIXED**

Found 2026-12-24. A method with other parameter types, another result or
another number of parameters was accepted, and a call through `dyn` was then an
access violation. A missing method was only noticed at a `dyn` use, or never.
Methods with `self: &mut Self` crashed when called through `dyn`.

**Fixed** (`src/lower/impls.rs`): each `impl` is compared with the trait when it
is declared (E0101, E0108, E0109, E0111), and `&mut Self` works through `dyn`.
A trait method that takes or returns `Self` elsewhere cannot be called through
`dyn` (E0117), as only the impl knows the type. **Verified** on both backends:
`tests/cases/impls_and_traits.txt`. **Limit:** a trait's methods cannot have
default arguments or type parameters.

## 228. Methods of generic records and `Self` worked only in simple cases — **FIXED**

Found 2026-12-24. `impl[T] Tr for Bx<T>` was E0110 or a crash for most uses;
`impl Bx[i64]` took `i64` for a type parameter; a method with its own type
parameter (`def pair[U]`) was E0110; `Self` as a result, literal or pattern was
E0209 or E0100; `P.make(5)` could not find `P`.

**Fixed** (`src/lower/instances.rs`): methods are made for each concrete type
that uses them. All of the above work, on records and choices. **Verified** on
both backends: `tests/cases/impls_and_traits.txt`.

## 229. The fields of a generic record's literal were not checked — **FIXED**

Found 2026-12-24. With `record Pair[T] { a: T, b: T }`, `Pair { a: 1, b: "s" }`
printed a pointer. `H { xs: [1, 5] }` for a `list<T>` was an access violation.
In a generic function whose type parameter had the same name, the literal took
the function's type. `kids: list()` and defaults such as `n: list<T> = list()`
got the wrong element type.

**Fixed:** the checker solves the record's type parameters, and every field and
default is made with its exact type. As a second line, `src/lower/flows.rs`
compares every value in the compiled program with the place it goes to; any
mismatch is an error instead of a wrong read.

**Verified** on both backends: `tests/cases/generic_records.txt`. The second
check gave no false alarm on the 782 corpus files checked. **Limit:** when the only field
that decides the type is itself a generic literal written after an empty
`list()`, the list needs an annotation (E0207).

## 230. A record that contains itself overflowed the compiler's stack — **FIXED**

Found 2026-12-24. `record Node { v: i64, kids: list<Node> }` ended `iris` with
"thread 'iris-compile' has overflowed its stack", also on the 2026-12-19 binary.

**Fixed:** such records work through `list`, `option`, `map`, `chan` and `dyn`,
generic ones included. A record that directly holds itself, and a generic one
that contains itself with ever larger arguments, is E0131. **Verified** on both
backends: `tests/cases/recursive_records.txt`; the compiled form round-trips in
`tests/ir_binary_serialization_deserialization.rs`.

## 231. About 80 more built-ins took any argument — **FIXED**

Found 2026-12-24, after #161. `file_exists(1)`, `max("a", "b")` and
`contains(list(1, 2), 1)` compiled; `list_contains` on records was always
`false` natively; `log2(8)` failed to link.

**Fixed** (`src/lower/operands.rs`): the types and the number of arguments are
checked, inside generic functions too (E0109, E0110). **Verified:**
`tests/cases/builtin_arguments.txt`.

## 232. A closure in a field, list or program state could not be called twice — **FIXED**

Found 2026-12-24. `(h.f)(1)` moved the closure out, so a second call was E0382
or E0507. `hook(1)` for a closure in program state, and a brought function as a
value (`lib.twice`), were E0100. A closure with captures could not be assigned
to program state (E0101).

**Fixed:** calling a closure where it is kept borrows it. **Verified** on both
backends: `tests/cases/closures_in_places.txt`. **Limit:** closures have no
`.clone()`; lend one with `&f`.

## 233. Smaller wrong results found on the way — **FIXED**

Found 2026-12-24.

- `continue` in `for i in a..b by s` went on by 1 instead of `s`, and `s` was
  evaluated on every pass.
- `list_slice(xs, 0, 100)` was empty in the interpreter.
- `return` in a closure was not checked against the other branches (E0209 now).
- A function whose every branch returns, `panic(..)` or `exit(..)` as the value
  of a branch, and a `while let` body ending in a call without a value were refused.
- `iris fmt` refused negative, constant and list patterns, files with a byte
  order mark and arguments named `by` or `to`, and turned `(p)` into a tuple.
- A file that starts with a byte order mark was E0001.
- `println(math.nothere(1))` said that `math` does not exist; it now names the
  missing function and the nearest one.

**Verified** on both backends: `tests/cases/*.txt`, and the formatter tests in
`src/formatter/mod.rs`. Formatting 864 programs twice gave the same text the
second time, and every program still did the same.


## 234. A module read back from its binary form had no definitions — **FIXED**

Found 2026-12-24. `serialize_module` wrote functions only. After
`deserialize_module`, a program with a record failed to compile natively
(`base element of getelementptr must be sized`); choices, traits, program
state and the captures of closures were not written either. A tape handle was
read back as a slice. Only the library API was affected (`deserialize_module`
and `QueryEngine::with_disk_cache`): `iris` itself does not read this form.

**Fixed** (`src/codegen/ir_serial.rs`): the definitions are written too, and the
format version is 2. Data written as version 1 is refused with an error.
**Verified** natively: `tests/ir_binary_serialization_deserialization.rs`.
**Limit:** source positions, attributes and names of variables are not kept, so
a restored module has no debug information.

## 235. Effect handlers gave wrong answers or crashed — **FIXED**

Found 2026-12-24. The arms of `handle { .. } with { .. }` were not
type-checked, and nothing tied an installed handler to its block:

- An arm that answered `echo(s: str) -> str` with a number crashed natively.
  `val r: str = handle { ask(1) }` compiled for an `i64`.
- After `return`, `break`, `continue`, `?` or a caught error left the block, its
  handlers stayed in force: a later `ask(7)` was still answered by them.
- An arm that performed its own operation called itself until the stack
  overflowed.
- Beyond 64 nested blocks, native code wrote past the end of a table.
- Natively, threads started in the block had no handlers. In the interpreter,
  functions called from the block had none either, and an error inside an arm
  became the answer `0`.
- An operation with more than seven arguments did not compile natively.
- A handler for an operation named as a built-in (`pow`) was ignored.
- Naming a C function in any handler stopped its other calls: "no real
  implementation".
- `drop` of a value passed to a handled operation ran twice.
- An arm could not use the program's constants, nor `none()` or `list()`.

**Fixed** (`src/lower/handlers.rs`, `check_handler_arm` in
`src/lower/typeck.rs`, the runtime and the interpreter): an arm is checked
against the operation's declaration. Handlers end with their block on every way
out. An operation in an arm goes to the handlers outside the block. Threads and
tasks take over the handlers in force where they are created. An operation looks
at its arguments, as a C function does, so the caller runs their `drop`; an arm
that gives such a value away is E0507.
**Verified** on both backends: `tests/cases/handlers.txt`, 25 of its 26 cases
(the other is #236).
**Limits:** a C function that a handler also names is looked up in the C
library when the program runs; this was run on Windows only, and one that is in
a static library is not found.

## 236. Built-in names that nothing implements — **FIXED**

Found 2026-12-24. `time_ms`, `random_i64`, `random_f64`, `eprint` and
`assert_eq` passed `iris check` and then failed to build, on both backends. They
are E0100 now; `std.time` has `now_ms`, and `std.testing` has `assert_eq`. A call
of each of the 276 built-in names the compiler lists was built to look for more;
there were none.

In the interpreter, `exit(code)` lost everything the program had printed before
it. The output is written first now.

A block with an `await` inside, `val x = { await f(); 5 }`, stopped the
interpreter with an internal error (E0401). **Verified** on both backends:
`tests/cases/handlers.txt`.

## 237. `panic`, `exit` and failing threads ended programs differently — **FIXED**

Found 2026-12-24.

- `if n > 0 { "yes" } else { panic("no") }` was refused (E0208): `panic` and
  `exit` counted as an `i64`. They now fit where any type is wanted.
- A failure in a `spawn` ended a native program. In the interpreter, a `recv`
  that waited for the failed thread stopped with an internal error (E0900). The
  first failure now ends the program on both, with exit code 101.
- `exit(n + 1)` under `--emit eval` was reported as a failed program with exit
  code 1. It gives the program's code now.
- A handler with two arms for one operation used the first and said nothing. It
  is E0102 now.

**Verified** on both backends: `tests/cases/ending_early.txt`.
**Limit:** when `main` ends, threads that still run, and jobs that no thread has
taken yet, get one second. Then the program ends with them. Join or `recv` what
must be finished. Both backends do the same since 2026-12-26; native code dropped
queued jobs before.

## 238. An annotation on a built-in's result was not compared — **FIXED**

Found 2026-12-24. `val s: str = args()` compiled and printed a list. So did
`val b: bool = arange(..)` and an assignment such as `text = len(xs)`; the
variable then held a value of another type. These are E0202 now.
**Verified** on both backends: `tests/cases/annotations.txt`.

## 239. A type alias was a type of its own — **FIXED**

Found 2026-12-24. After `type Row = (i64, str)`, a `(i64, str)` was not accepted
where a `Row` was wanted. An alias of a record had no fields, one of a generic
record had no methods, and an unknown or circular alias was accepted.

**Fixed** (`src/compiler/aliases.rs`): an alias is replaced by what it stands
for before anything else reads the program, also in a brought file and in a
`mod` block. A circular alias is E0103 and an unknown type E0111. An alias
without `pub` cannot be used in another file (E0111).
**Verified** on both backends: `tests/cases/type_aliases.txt`.
**Limit:** an alias takes no parameters of its own.

## 240. Generic records from another file — **FIXED**

Found 2026-12-24. With `pub record Pair[T] { .. }` in `lib.iris`, a function of
the program that returned a `Pair<i64>` was refused: "returns `Pair__i64`, but
this value is `lib__Pair__i64`". `val p: Pair<str> = lib.make_ints()` was
accepted. Records of this kind printed as `<val:22>` natively, and errors named
the file (`lib`) where they meant the record.
**Verified** on both backends: `tests/cases/annotations.txt`.

## 241. Integers other than `i64` — **FIXED**

Found 2026-12-24. Native code for `i8` and `u8` arithmetic often did not build
(E0300), nor did a function that kept two such values in a closure, an option or
a channel. `5 - 6` in `u64` printed `-1`, a `u32` of 4294967295 printed `-1` natively, and
`-x` of the lowest `i32` gave the same number.

**Fixed** (`src/ir/ints.rs`, which both backends, constant folding, `--simd` and
CUDA code follow): `+ - * / %`, `-x`, `abs` and `pow` stop with E0409 when the
result does not fit the type, and with E0402 for a division by zero.
`wrapping_*` wraps and shifts count at the width of the type. `u64` and `usize`
are unsigned up to 18446744073709551615, also in comparisons, text and JSON.
`x to T` keeps the low bits of an integer, a float outside `T` becomes its
nearest end, and NaN becomes 0.
**Verified** on both backends: `tests/cases/numbers.txt`; 161 small programs, one
for each type and operation, gave the same output natively and interpreted. 100
`par for` programs gave the same output with `--simd`. CUDA code is only
generated and tested on the CPU.
**Since 2026-12-27** an `atomic` holds any type of number, and `atomic_add`
stops with E0409 when the sum does not fit: `tests/cases/atomics.txt`.
**Limits:** `static_assert` computes in `i64` and `f64` whatever the declared
type. A tensor divided by zero element
by element gives 0. `list_sum` takes `i64`, `i32` and floats.

## 242. A number that its type cannot hold, and the type of a constant — **FIXED**

Found 2026-12-24. `const NAME: str = 3` compiled and printed `3`, and
`const LIMIT: u8 = 256` printed 256: the declared type of a constant was not
read, so an `f32` constant was an `f64` and an `i32` one an `i64`. A literal
outside its type, `val a: u8 = 256`, was accepted or failed to build. Program
state could not be a `u8` at all.

A literal its type cannot hold is E0124 now, and a constant has its declared
type (E0202 otherwise). A plain number takes the type of the other argument in
`pow`, `band`, `bor`, `bxor`, `shl`, `shr`, `wrapping_*` and `clamp`, as it did
in `x + 1`. `-9223372036854775808` can be written.
**Verified** on both backends: `tests/cases/numbers.txt`.
**Limit:** a decimal literal is at most 9223372036854775807. Write a larger
`u64` in hexadecimal.

## 243. Operators on types that do not have them — **FIXED**

Found 2026-12-24. `true + false` printed `true` natively, and `<` on two lists
printed `false`; the interpreter stopped with a type error. `-` on a list, a map
or a `str` passed `iris check` and failed to build. `==` compared functions and
channels by address natively. `x to T` for something other than a number, and
arithmetic between a `grad` and a number, did not build.

`iris check` now refuses an operator that a type does not have (E0202) and says
what to use (`src/pass/operator_rules.rs`). `==` works for everything but
functions, handles, tensors and what holds them. `<` works for numbers, `bool`,
`str`, `grad` and choices whose variants hold nothing, in the order they are
declared. A `grad` works with numbers on either side.
**Verified** on both backends: `tests/cases/operators.txt`, and 429 programs for
the pairs of operator and type.
**Limit:** only the first such error of a program is reported.

## 244. Built-ins that took any argument: sparse lists, tensors and `grad` — **FIXED**

Found 2026-12-24. `list_insert(xs, 0, "a")` and `list_concat` of a `list<i64>`
and a `list<str>` passed `iris check`; natively both stopped with "out of
memory". `list_mean` of strings stopped when it ran, and `panic(3)` did not build
natively. Native code printed a sparse list as `<val:-2092040256>` and
`grad(3.0)` as `4607182418800017408`, and did not free the sparse list.

These arguments are checked now (E0110 and E0202), `sparse<T>` keeps the type of
its list, and both backends print the same text.
**Verified** on both backends: `tests/cases/builtin_arguments.txt`.

## 245. A database handle was a memory address — **FIXED**

Found 2026-12-24. `db_exec(db, ..)` after `db_close(db)` crashed on both
backends, and so did an invented handle.

Other differences: natively, `i32`, `f32` and `bool` parameters were stored as
text, a missing parameter became NULL, and a `REAL` column was read with 15
digits, so 0.1 + 0.2 came back as another number. With parameters, a second
statement in the same string was left out and reported as done.

**Fixed** (`src/interp/database.rs`, `iris_db_*` in the runtime): a handle is a
place in a table. A closed or invented handle fails like any database error: -1,
or no rows. Whole numbers and `bool` are stored as INTEGER, floats as REAL. There
must be one value for each `?`, and one statement.
**Verified** on both backends, also with four threads on one database:
`tests/cases/databases.txt`.
**Limit lifted on 2026-12-26:** `db_query` gives no rows both for an error and for
an empty result, and `db_error()` tells which: it gives the reason why the last
`db_*` call of the thread failed, or an empty text.

## 246. Embedded bundles needed functions that nothing defined — **FIXED**

Found 2026-12-24. A bundle from `src/codegen/embedded.rs` called the runtime's
checks for overflow and division by zero, which are not part of it, so it did not
link. The bundle now defines them. A failed check calls the board's fault handler
with a code; `docs/embedded.md` lists the codes.
**Tested** for a Cortex-M4F object: it needs only the board's functions and the
compiler library (`tests/embedded_allocation_free.rs`).
**Limit:** nothing was run on a board for this change.

## 247. Smaller wrong results and messages — **FIXED**

Found 2026-12-24.

- `2 to bool` was `false` natively. Any number but 0 is `true` now.
- An `f32` constant was computed as an `f64` natively, so `(a + b) to f64`
  printed `0.30000000000000004` and the interpreter `0.30000001192092896`.
- A `u8` or `u64` taken out of an option did not build natively.
- "Value moved here" could point at an earlier read of the value.
- A mistake in a constant was reported once for each function.
- Operator errors inside `println(..)` pointed at `println`.
- `to_i64(x)` was in the book but never existed. The error now shows
  `x to i64`.
- The editor offered four names that are not built-ins, and wrong arguments for
  `fill` and `sparsify`.
- `exp(1.0e21)` and other constants too large for a float did not build
  natively. They are `inf`.

**Verified** on both backends: `tests/cases/numbers.txt` for the first three.

## 248. `json_stringify` crashed or wrote `null` for nested values — **FIXED**

Found 2026-12-24. "Before" in #248 to #268 is the release build of 2026-12-19,
where the same program could be run with it.

- A record crashed native code. A list in a list, and a list of numbers inside a
  tuple, were written as `null`. A choice without a payload was written as `0`.
- Every value made of numbers, text, options, lists, maps, tuples, records and
  choices is written out now, the same on both backends.
- A channel, a function or another handle inside the value is E0202. It was
  written as `null`.

**Verified** on both backends: `tests/cases/json_text.txt`.
A record was still written with the positions of its fields as names,
`{"0":1,"1":"x"}`, and a choice by its number. Both have used names since #311.

## 249. Regular expressions could run for ever, and mistakes in them were ignored — **FIXED**

Found 2026-12-24. Both backends had their own matcher, and tried every way through
a pattern in turn, so `(a*)*b` on a long text did not end.

- Both follow all ways at once now. The time grows with the length of the text
  times the size of the pattern.
- A pattern that is not valid stops the program with E0406 and says why: `(ab`,
  `*a`, `[z-a]`, a `\` at the end. Before, such a pattern matched something else.
- A match is made of whole characters, not bytes, so `h.t` finds `hét`.

**Verified** on both backends: `tests/cases/regular_expressions.txt`.
**Limit:** no back-references and no look-around. [SPEC.md 17.6](SPEC.md) lists what
a pattern can contain.

## 250. `arange` and `linspace` gave the wrong number of elements — **FIXED**

Found 2026-12-24. `arange(0, 10, 1)` had 11 elements, a negative step gave a wrong
list and a step of 0 never ended. `arange` stops before its end now, in both
directions, and a step of 0 is E0406. `linspace` gives its two ends exactly.
**Verified** on both backends: `tests/cases/loops.txt`.

## 251. A short loop that did not count by one ran the wrong passes — **FIXED**

Found 2026-12-24. The optimizer writes out loops with a small, known number of
passes. It took every such loop to count by one: `while i < 6 { println(i); i = i + 2 }`
printed 0 to 5. An effect in the condition ran once instead of on each pass, or
not at all. Both backends were wrong in the same way, since both run the optimizer,
so comparing them did not show it.
**Verified** against results worked out without the compiler: `tests/cases/loops.txt`
and the random programs of `tests/random_programs.rs`, which compute the expected
output in the test itself.

## 252. Work was moved out of a loop although the loop changed its input — **FIXED**

Found 2026-12-24. `to_str(xs)` next to `push(xs, i)` gave the same text on every
pass, because it was computed once before the loop. An instruction that can fail
could also fail before the output of the first pass. Only instructions that depend
on nothing but their operands, and cannot fail, are moved now.
**Verified** on both backends: `tests/cases/loops.txt`.

## 253. A simplified value could be used under its old name — **FIXED**

Found 2026-12-24. Constant folding replaces `x + 0` by `x`. It missed uses in a
block that stands earlier in the compiled function but runs later, which could end
in E0900. All uses are replaced now.
**Verified** on both backends with the random programs of
`tests/random_programs.rs`, one of which found it.

## 254. A value changed on one way and given away on the other — **FIXED**

Found 2026-12-24. `if c { g.id = 3 } else { val b = g }` was refused with E0382,
although no way through it uses `g` after the move.
**Verified** on both backends: `tests/cases/moved_on_one_way.txt`.

## 255. A name declared in a loop could change an outer one — **FIXED**

Found 2026-12-24. Assigning to a `var` in a loop inside a loop, where an outer
variable has the same name, changed the outer one, crashed, or stopped the compiler
with E0900. Each name is its own variable now, also with another type.
**Verified** on both backends: `tests/cases/loops.txt`,
`tests/cases/moved_on_one_way.txt`.

## 256. A payload that an arm changed was dropped too early, or never — **FIXED**

Found 2026-12-24. `when next() { some(g) => { set(&mut g); println(g.id) } }` ran
`drop` before the `println`. In a loop, a payload that an arm changed was not
dropped at all. A part that an arm changes, lends or gives away now belongs to the
arm and is dropped where the arm ends.
A guard that changes such a part, or lends it with `&mut`, is E0507: the next arms
may still need the value.
**Verified** on both backends: `tests/cases/changed_payloads.txt`.

## 257. A payload could be used after it was given away — **FIXED**

Found 2026-12-24. After `when m { some(g) => eat(g), none => {} }` a second match on
`m` read the part that `eat` had dropped. It is E0382 now, except when the second
match does not name the part.
**Verified** on both backends: `tests/cases/changed_payloads.txt`.

## 258. `drop` was missing after a move on one way — **FIXED**

Found 2026-12-24. A value given away in an `if` inside another `if` never ran `drop`
on the ways that kept it.
**Verified** on both backends: `tests/cases/moved_on_one_way.txt`, and the random
programs of `tests/random_programs.rs`, which expect every `drop` once.

## 259. Writes through `&mut` were lost in threads, handlers, closures and loops — **FIXED**

Found 2026-12-24. In the body of a `spawn` or `par for`, in the arm of a handler, in
a closure, and for the variable of a loop, `bump(&mut n)` changed a copy that nothing
read. `n` has the new value there now.
**Verified** on both backends: `tests/cases/lent_variables.txt`.

## 260. A closure sometimes shared the variable it had captured — **FIXED**

Found 2026-12-24. A closure copies the variables it uses. If the variable was also
lent with `&mut` somewhere, it used the variable itself: calls changed each other's
result, and a closure that outlived the function was refused. It always copies now,
and each call starts from the copy.
**Verified** on both backends: `tests/cases/lent_variables.txt`.

## 261. A variable lent with `&mut` could not be used after an `await` — **FIXED**

Found 2026-12-24. Such a program was refused with E0202, or printed the value from
before the change. The variable now moves with the task.
**Verified** on both backends: `tests/cases/lent_variables.txt`.
**Limit lifted** (checked on 2026-12-26 on both backends): a fixed-size array and
a `&mut` borrow can be used after an `await`.

## 262. `select` arms that receive nothing — **FIXED**

Found 2026-12-24. `v = recv(c) => ..` was refused with an error about types that did
not name the cause. The arm waits on the channel itself, `v = c => ..`; anything
else is E0124. An arm's value was lost when it had another type than the channel.
**Verified** on both backends: `tests/cases/lent_variables.txt`.

## 263. Gradients followed names instead of values — **FIXED**

Found 2026-12-24. `tape`, `backward` and `grad` found the taped numbers by the names
of variables in the source.

- Wrong gradients without an error: through a helper with a loop or an early
  `return` (1 instead of 13), through a branch or a loop variable that starts as a
  plain number, and through a helper whose variables have names that the caller uses
  too.
- Recursion, and `backward` in a helper, did not build (E0300).
- `backward` or `grad` on a number that no `tape(..)` went into, or that went
  through a list, a record, an option, a result, program state, a `dyn` value or a
  closure in a container, is the new error E0132. So is a rounded number.
- `pow`, `min`, `max` and `clamp` of a `grad` value stopped in the back end. They are
  E0202, as `sin` was.

**Verified** on both backends: `tests/cases/gradients.txt`. Each operation is compared
there with a numerical derivative.
**Limits:** natively, more than 33,554,432 `tape(..)` values in use on one thread stop with
E0405. A loop gives back the values of each pass, unless a variable outside the loop
keeps one of them or a number computed from one. `grad_of` is numerical: about 12
correct digits for a smooth function of an `f64` since 2026-12-26, and 6 before.

## 264. Changing an element with `drop` ran `drop` twice — **FIXED**

Found 2026-12-24, in builds after 2026-12-19. `for t in gs { t.id = 5 }` made a second
record for the element and dropped both. It is E0507 now: write `gs[i].id = 5`.
`hs[1].g.id = 8` dropped the old value although only its field changed.
**Verified** on both backends: `tests/cases/changed_elements.txt`.

## 265. Parts of loop elements were refused, or moved twice — **FIXED**

Found 2026-12-24.

- `for o in options { if let some(p) = o { eat(p) } }` was refused with E0382, as if
  every pass had the same element. So was `options[i]` in a loop.
- A part of a variable from outside the loop could be given away again when the
  variable got a new value on some passes only. That is E0382 now.

**Verified** on both backends: `tests/cases/parts_of_elements.txt`,
`tests/cases/changed_payloads.txt`.
**Limit:** giving away an element that has no `drop`, or a part of it, does not mark
the list: `eat(xs[0])` twice is accepted.

## 266. `for (a, b) in xs` used up the list and refused arrays — **FIXED**

Found 2026-12-24. The list could not be used after such a loop (E0382), unlike after
`for x in xs`. `for (a, b) in [(1, 2)]` was refused with E0110. The names stand for
the parts of each element now, and the list stays as it is. A `for` over a map says
to use `map_entries` or `map_keys`.
**Verified** on both backends: `tests/cases/taken_apart.txt`.
**Limit:** the names cannot be patterns: `for ((a, b), c) in xs` is E0005.

## 267. `val (a, b) = ..` ignored parts, and crashed the compiler — **FIXED**

Found 2026-12-24. `val (a, b) = (1, 2, 3)` ignored the 3, although E0125 is documented
for it. `val (a, b) = xs` on a list was an internal compiler error (E0902). They are
E0125 and E0124 now. Write `_` for a part that is not needed.
**Verified**: `tests/cases/taken_apart.txt`.

## 268. An empty body after a name was read as a record — **FIXED**

Found 2026-12-24. `if done { }`, `while busy { }` and `for x in xs { }` were refused
with E0005, because `done { }` can also be a record with its default values. In front
of a block it is the empty body now, unless the block or more of the expression
follows on the same line, as in `if p == Config { } { .. }`. `iris fmt` reads it the
same way.
**Verified** on both backends: `tests/cases/branches.txt`.

## 269. The editor's rename changed other names, comments and text — **FIXED**

Found 2026-12-24 in the language server (`iris lsp`).

- **Rename and find references** went by spelling. Renaming a local `x` also changed
  the `x` of other functions, in comments and in strings. They follow the meaning of
  the name now: a local name is renamed where it can be used, and in `f".."` values.
  A record pattern `P { x }` becomes `P { x: new }`. A name that is not local, such as
  a function or a field, is still renamed by spelling, except where the word is a
  local name, a comment or text.
- **Go to definition** on a parameter went to the first function with a parameter of
  that name.
- **Type hints** showed `: inferred` for almost every `val` and `var`. They show the
  type that the checker found, also in methods and inside `if`. Where it is not known
  there is no hint. Hover and completion use the same types.
- **Completion** offered the local names of every function. Inside a function it
  offers those that can be used at the cursor.
- **Names bound by patterns** had no hover, definition or completion.

Limits: rename works within one file. It does nothing while the file has a syntax
error. A function and a field of the same name are renamed together.
**Verified** by the tests in `src/lsp/local_names.rs`.

## 270. Native `str_reverse` and `split(s, "")` broke characters into bytes — **FIXED**

Found 2026-12-24 by comparing the backends. Natively `str_reverse("aéz")` gave text
that is not valid UTF-8, and `split("aéz", "")` gave four parts, two of them half a
character. Both work on whole code points now, as the interpreter did.
**Verified** on both backends: `tests/cases/text.txt`.

## 271. JSON and encoded text were read too loosely — **FIXED**

Found 2026-12-24 by reading `std.json` and comparing the backends on 316 inputs.

- **`json_parse`** split the text at every `,` and `:`. A comma inside a value or a
  nested object gave wrong pairs. It reads the whole object now, and nested values
  stay JSON text.
- **`json_encode`** did not escape: `["k", "say \"hi\""]` gave `{"k":"say "hi""}`.
- **`json_query`** gave a value from text that is not JSON, such as
  `{"a": 1} trailing`, in native code only. Both backends give `""` now.
- **`hex_decode` and `base64_decode`** made up bytes for characters that do not
  belong there, and the backends differed. They give `""` for such text.

**Verified** on both backends: `tests/cases/json_text.txt` and `tests/cases/text.txt`.

## 272. Wrong values in `std.math`, `std.fmt`, `std.time`, `std.testing` and `std.uncertainty` — **FIXED**

Found 2026-12-24 by reading each module and running it at its limits.

| Call | Before | Now |
|---|---|---|
| `pow_i64(2, 62)`, `combinations(60, 30)` | stopped with E0409 | the exact number |
| `gcd(4, -6)` | `-2` | `2` |
| `tanh(400.0)` | `NaN` | `1` |
| `hypot(3.0e-8, 4.0e-8)` | `0` | `0.00000005` |
| `normalize_angle(1.0e9)` | ran one turn at a time, so an infinite angle never ended | one step |
| `sprintf("%.2f", ["1.999"])` | `1.90` | `2.00` |
| `sprintf("%.1f", ["9.99"])` | `9.0` | `10.0` |
| `sprintf("%x", ["255"])` | `255` | `ff` |
| ISO time of -1 ms | `1970-01-01T00:00:00.00-1Z` | `1969-12-31T23:59:59.999Z` |
| `assert_approx_eq` with NaN | passed | fails |
| `prob_exceeds_threshold(10.0, 1.0, 0.0)` | `0.5` for every input | `0.999999999999999` |

`iris` also printed an effect error for `sprintf` and then said there were no errors:
two parts of the check looked up the same name in a different order.
**Verified** on both backends: `tests/cases/library.txt`.

## 273. CSV fields with commas, hidden files and SVG text — **FIXED**

Found 2026-12-24.

- **`std.csv` and `std.table`** follow RFC 4180. A field with a comma, a quote or a line
  break was written without quotes and came back as several fields.
- **`std.path`**: `.hidden` had the extension `hidden` and no stem. `dirname("a//b")`
  was `a/`. `join_path("", "b")` was `/b`, the root folder.
- **`std.svg`** wrote `<` and `&` in text as they are, so the file was not valid.

**Verified** on both backends: `tests/cases/library.txt`.

## 274. Files were cut short, changed or lost without an error — **FIXED**

Found 2026-12-24 and 2026-12-25.

- **`copy_file`** went through text. In native code a file with a zero byte was cut
  there: 2 of 10 bytes were copied and the result was `ok(true)`. Each line end of a
  text file grew by one byte.
- **`read_text`** of such a file gave the part before the zero byte as `ok`. It is an
  error now; use `file_read_bytes`.
- **`r+`** opened a file in which every write failed, on both backends.
- **A mode that does not exist**, such as `rw`, opened the file anyway, and `rw`
  emptied it. `file_open` gives 0 now.
- **A closed file handle** crashed the program when used again. Calls on it do nothing
  and say so.
- **`file_lines`** split lines longer than 8,191 bytes, in native code only.
- **A full disk** shows only when the last bytes are written. Writing reports it now.
- **Reasons for a failure** were different on the two backends. Both say, for example,
  `cannot read x: no such file`.

Limit: file names that Windows does not allow, such as `a?b`, still give a different
text on each backend.
**Verified** on both backends: `tests/cases/files.txt`. The full disk was not tested.

## 275. `std.kv` could lose the whole store — **FIXED**

Found 2026-12-25. When the file could not be read, for example because another program
held it, the store counted as empty. The next write replaced it, and every other key
was gone.

- **A store that cannot be read** makes every write fail and stays as it is.
- **A write replaces the file in one step**, so a stop halfway leaves the old store.
- **Keys and values that the file cannot hold**, such as a key with a line break, are
  refused. They were reported as kept.
- **`kv_delete`** on a store that does not exist created an empty file.

Limits: use one store from one program at a time. `kv_put`, which is new, does not wait
for the disk. See the [library reference](stdlib-reference.md#kv).
**Verified** on both backends: `tests/test_kv_store.iris`, `tests/cases/library.txt` and,
for a locked file on Windows, `tests/confined_programs.rs`.

## 276. HTTP answers and requests were read wrongly — **FIXED**

Found 2026-12-25 with a server that answers in unusual but valid ways, on both backends.

- **Client.** The sizes in a chunked answer became part of the body. An answer that
  broke off was reported as complete. A server that kept the connection open made
  the client wait for its time limit. A space in the URL went out as it is. Host names
  over 255 bytes overwrote memory in native code.
- **`http_header`** found a header only with the same capitals.
- **Server.** It read the connection once, so it lost the body of a request that came in
  two parts. It reads one whole request now, at most a few seconds for each client, and
  gives the client time to read the answer.
- **`tcp_read_async`** ignored the read timeout of the connection.
- **WebSocket** frames over 65,535 bytes were written with a wrong length.

**Verified** on both backends: `tests/http_exchange.rs`, `tests/test_websocket_frames.iris`
and `tests/test_http_parsing.iris`.

## 277. HTTPS on Linux and macOS did not check the server — **FIXED**

Found 2026-12-25 by reading the native client. `http_get` accepted any certificate.
When the encrypted connection failed, it sent the request without encryption.
`http_send` gave no answer for `https` at all. Every call now goes through the system's
OpenSSL, checks the certificate and the host name, and fails if either is wrong.
`tls_accept` also waited forever for a client that said nothing; it has a time limit.
**Verified** with OpenSSL 3.5 on Windows, by building this part of the runtime against
it and connecting to trusted, wrong-host and unknown servers. The code compiles for
Linux and macOS and has not run there. Windows uses WinHTTP and was not affected.

## 278. A program in a sandbox could leave its folders — **FIXED**

Found 2026-12-25. The rules compared paths as text.

- **A link** inside an allowed folder led out of it: a native program could read, write
  and list `in/link/..` when only `in` was allowed. Both backends compare the place a
  path really leads to.
- **The interpreter** did not check `mkdir`, `readdir`, `path_exists`, `remove_file` and
  the Python calls, and compared capitals on Windows, so `PRIVATE` passed a rule
  against `private`.
- **Host rules** in the interpreter looked at the end of the whole URL, so a path that
  ends in an allowed name passed. On Windows a redirect could lead to any host.
- **`..` and names of devices** were refused without any policy too, so
  `serial_open("COM3")` always failed. They are refused only while a policy is in force.

**Verified**: `tests/sandbox_paths.rs` on both backends, the host rules by a unit test in
`src/security.rs`.

## 279. Names that are not English did not work on Windows — **FIXED**

Found 2026-12-25 in native code. `né日.txt` was written as `nÃ©æ—¥.txt`, and the real
file was not found. The same went for folders, environment variables, program
arguments, text typed at the keyboard and the output of `shell`. All of these use
Windows' own wide characters now.
**Verified** on both backends: `tests/cases/files.txt`. Typed input and a console with an
old code page were checked by hand.

## 280. Shell, Python and serial ports — **FIXED**

Found 2026-12-25 in both backends.

- **`py_eval` and `py_call`** passed code through the shell in quotes, so quotes and `%`
  in the code changed it. Output was cut at 64 KB, and a second call overwrote the
  result of the first. Python is started directly now, and each call has its own result.
- **`serial_configure`** used the form of `stty` that only Linux has. It sets the port on
  Windows and macOS too, and says when it cannot.
- **`lib_open`** gave -1 in the interpreter and 0 in native code when a library is
  missing (#41). Both give 0.

**Verified** on both backends: `tests/cases/files.txt` and `tests/test_serial_packets.iris`.
Serial ports were tested through files and pipes, not with a device.

## 281. The interpreter printed everything at the end — **FIXED**

Found 2026-12-25. Under `IRIS_FORCE_INTERP=1` the output appeared when the program
ended. A prompt before `read_line` was not visible, a server printed nothing, the output
of `shell` came first, and lines of several threads came in the wrong order. The command
line prints at once now. Programs that use the compiler as a library still get the text
as a whole.
**Verified** by hand with prompts, pipes and threads; `tests/http_exchange.rs` needs it for
its server.

## 282. No program could be built for WebAssembly — **FIXED**

Found 2026-12-25. The C runtime did not compile for wasm32, because a block header has
40 bytes there and the runtime needs a multiple of 16. The test took the failure for a
missing toolchain and passed.
**Verified** with the WASI SDK's libraries and Node: `tests/wasm_target_codegen.rs`. It is
skipped when `IRIS_WASI_SYSROOT` is not set.

## 283. `std.ais` took a missing reading for a safe one — **FIXED**

Found 2026-12-25.

- **Self model.** A reading that was missing or not a number gave
  `safe true, critical false, risk 0`. It gives `safe false, critical true, risk 1`.
- **Safety rules** on a value that is not a number passed. They fail now. A rule on a
  variable that the state does not have passed as well; it stops the program (E0406).
- **A homeostat** kept `NaN` in its accumulated error after its sensor worked again.
- **A learned model** did the same after one bad sample.
- **`model_load`** left out a line that is not a number, so every weight after it got the
  wrong place. It gives an empty list.
- **`adaptive_predict_with_uncertainty`** derived the variance from the prediction itself.
  It is the mean squared error of the recorded predictions; before there are two, it is
  infinite and the confidence is 0.

**Verified** on both backends: `tests/cases/autonomy.txt`.

## 284. Wrong results in `std.rl`, `std.ml` and `std.tensor` — **FIXED**

Found 2026-12-25.

- **Exploration** never chose the last action, and replay never drew the newest entry.
- **Scaling** turned a column of small numbers, such as `0.0000001` and `0.0000002`,
  into zeros. `r2_score` gave 1 for such targets, whatever the prediction.
- **`tanh`** of large numbers was `NaN`.
- **A failed training step or model run** gave the loss `0` or an empty answer as `ok`. It
  gives `NaN` or an error.
- **`tensor_attention`** used `exp(score)` as the weight, so the weights did not add up
  to 1.
- **A tensor element outside its shape** gave another element, and tensors of different
  sizes were added as far as the first one went. Both stop with E0403.

**Verified** on both backends: `tests/cases/autonomy.txt`, and `tests/ml_libraries.rs` for
training steps and model runs. In the interpreter these were fixed later, in #313.

## 285. Program state and limits of programs run inside another — **FIXED**

Found 2026-12-25 in the interpreter, which `std.reflect`, `std.meta` and `iris evolve` use.

- **State of an earlier program.** Program state was kept by the address of the module. A
  later program at the same address found its `var` already set.
- **Limits for each call.** The step limit counted from zero in every call, so a program
  with many calls ran far longer than allowed. The gates of `iris evolve` were affected
  too. The limit covers the whole run now, so a candidate that passed before may be
  refused; raise `max_interpreter_steps` if it is right.
- **First values of `var`** ran without the check for effects.
- **Deep recursion** ended the whole process when the caller's stack was small.
- **Transactions** in the same folder on different threads used the same journal name.

Limit: the step limit covers time, not memory.
**Verified**: `tests/confined_programs.rs`.

## 286. The JIT stopped at `sin` and `cos` of the same value — **FIXED**

Found 2026-12-25. LLVM joins `sin(x)` and `cos(x)` into one call, `sincos`, which MinGW's C
library does not have for the JIT to find. Programs built with `--emit binary` were not
affected.
**Verified** on Windows: `tests/orc_jit_in_process.rs` and `tests/evolving_turtle.rs`.

## 287. `std.meta` could not replace a public function — **FIXED**

Found 2026-12-25. The span of a function began after `pub`, so the edited source had the
word twice. Source that brings a module of the standard library was refused; files are
still refused there.
**Verified**: `tests/confined_programs.rs`.

## 288. Programs started in the same second got the same `uuid()` — **FIXED**

Found 2026-12-25. The native `uuid()` began from the clock in whole seconds. Ten programs
started one after the other printed one ID between them, and now print ten. Both backends take
the 122 random bits from the operating system.

`random_bytes_hex` and `ed25519_generate_keypair` gave an empty text when the system had no
random numbers, which was always so on WASI. The program now stops, and WASI has a source of its
own. `random_bytes_hex` also gave at most 1 MiB without saying so. It gives up to 1 GiB, and stops
on a count that is negative or larger.
**Verified**: `tests/test_crypto_vectors.iris` and `tests/uuid_and_random.rs` on Windows, both
backends. The WASI source compiles; no program has run with it.

## 289. `iris test --sandbox` ran tests without a sandbox — **FIXED**

Found 2026-12-25. Every command accepts `--sandbox`, but only `run`, `profile`, `dap` and
`--emit` applied it. A test or a benchmark could start a shell command, and `bug-report --run` and
`watch` did not pass the option on. The options that every command accepts are now applied
before the command starts, and passed to each `iris` it starts.
**Verified**: `tests/global_options.rs` for `run`, `test`, `bench`, `profile` and `bug-report`;
`watch` by hand.

## 290. `iris check --strict-effects` found nothing — **FIXED**

Found 2026-12-25. `check` and `test` ignored the option (#289), so a function declared
`effect alloc` that prints passed. Three more faults showed once it worked:

- The `effect` clause of a method was never compared with its body, on any command. It is now, and
  a method with effects needs a clause.
- The errors had no place in the source, and used codes that `iris explain` gives another
  meaning. A missing clause is E0307 (was E0301), an effect that the caller does not have is E0308
  (was E0302), and a clause that leaves an effect out is E0309 (was E0303). E0305 and E0306 have
  explanations now.
- 21 functions of the library had incomplete clauses. Two were public before this version:
  `http_serve_keepalive` and `http_serve_tls` can stop the program, and now say `throw`.

A callback taken out of a list is refused (E0305), because the compiler cannot tell which
function it is.
**Verified**: `tests/global_options.rs`, `tests/stdlib_strict_effects.rs`,
`tests/effect_clauses_survive_mangling.rs`.

## 291. `hmac_verify` told where a wrong signature differs — **FIXED**

Found 2026-12-25. It compared with `==`, which stops at the first difference, though the book
called it constant-time. It now uses `timing_safe_equal`. The time itself was not measured.
`hmac_simple` is `sha256(key + ":" + data)`, not an HMAC. The book recommends `hmac_sha256_hex`
now, and `projects/lattice_audit`, which labelled its seal HMAC-SHA256, uses it.

## 292. `iris bench` refused programs with a `bring` — **FIXED**

Found 2026-12-25. It read the one file alone. Its "Eval" time was the build, the first start and
the program together: 2.0 s for a program that takes 8 ms. The phases are now parse, compile,
build and run, and it times a program that has started before, because Windows scans a new file
first.

Three faults on the way:

- Evaluation looked for the end of the program every 50 ms, so each `--emit eval` waited up to
  that long. It now looks after 1 ms, then after a twentieth of the time so far.
- A program that the system refused to start was reported as "no result after 10s".
- `iris test` and `iris bench` gave a type error without its code and line.
**Verified**: `tests/global_options.rs`.

## 293. A GPU build needed CUDA's math library for functions it never ran — **FIXED**

Found 2026-12-25 by `tests/cuda_offload.rs`. `--gpu cuda` compiled every function that could run
on a device, so `bring std.tensor` alone asked for NVIDIA's `libdevice` (for `exp`, `tanh`) and
the build stopped on a computer without the CUDA toolkit. It now compiles the bodies of `par for`
loops, the `@kernel` functions and what they call.

**Limit:** no kernel has run on an NVIDIA GPU; the tests run the device code on the CPU.

## 294. Two programs could turn an angle for ever — **FIXED**

Found 2026-12-25. `wrap180` in `projects/mission_intelligence` and `wrap_angle` in
`projects/turtlesim_autopilot` added or took away one turn at a time until the angle was in
range. An infinite angle never is, and for a very large one the step is lost in rounding. Both now
use arithmetic, and the autopilot stops the turtle when its pose is not a finite number.
**Verified** on both backends: `projects/mission_intelligence/selftest.iris` and
`projects/turtlesim_autopilot/simulate.iris` assert ordinary, very large and infinite angles.

## 295. A native program did not find the compiler's libraries — **FIXED**

Found 2026-12-25. `iris run`, `iris test` and `--emit eval` build a program in a temporary folder.
It looked for `iris_evolve_host` and `iris_net_tls` in its own folder, in `target/` and on the
`PATH`, but not beside the `iris` that started it, so `std.evolve` and TLS sockets failed when the
compiler was not on the `PATH`. On Linux and macOS a program did not look in its own folder
either. Programs now look in their own folder, then beside the compiler that started them
(`IRIS_HOST_DIR`, which the compiler sets), then where they did before. `std.ui` does too.

`evolve_open` gave one error for a missing library and for a manifest that is not valid. It now
says which of the two it was.

The C runtime also did not compile for macOS: it used `INT_MAX` without `<limits.h>`.
**Verified** on Windows: `tests/std_evolve_module.rs`. For Linux and macOS the runtime was only
compiled, with Zig 0.17.1 for Linux x64 (glibc and musl) and macOS ARM64, not run.

## 296. `read_key` and `read_password` ignored piped input on Windows — **FIXED**

Found 2026-12-25. Native programs on Windows read these from the keyboard even when the input was
a pipe or a file, so `echo secret | program` waited for ever. Now they read the input that the
program was given.

- At the end of the input, `read_key` gives -1 on both backends. The interpreter gave 0.
- A password with letters outside ASCII came out in the console's code page. It is UTF-8 now.
- The interpreter showed a password while it was typed, and `read_key` waited for Enter. It now
  does what native code does.
- `term_rows` and `term_cols` gave leftover memory when the output was not a terminal. They give
  24 and 80. The interpreter gave these even in a terminal, and now gives the real size.
- `read_line` in the interpreter dropped every line end character at the end of a line. Both
  backends now drop one line end.

**Verified** on both backends with pipes: `tests/keyboard_input.rs`. In a Windows console, by
hand: single keys, an arrow key, a password with `é` and a backspace, and the size of the window.
**Limit:** in a Linux or macOS terminal this has not been tried; the code only compiles for them.

## 297. `iris pkg` could delete other folders and run commands, and locks were not repeatable — **FIXED**

Found 2026-12-25.

**Security.** An install trusted what a package's `iris.toml` said, also for a dependency of a
dependency that the project never named.

- A dependency's name is the folder that an install replaces. A package with a dependency called
  `../../../precious`, or a full path, deleted that folder and put its own files there.
- A git address such as `--upload-pack=COMMAND` was read by git as an option and ran the command.
- The project's own `name` is the file that `iris pkg build` writes and `iris pkg clean --all`
  removes. A project named `../../mine` wrote or removed a file outside its folder.

A project's name is a plain file name now. Names of dependencies have letters, digits, `-`, `_`
and `.` between them. Git addresses, branches, tags and commits cannot be empty or start with `-`.
Anyone who installed a package from a source they do not trust with an older version should check
their files.

**Versions.**

- `rev = ".."` worked only for the newest commit, so `iris pkg install --locked` failed as soon as
  the repository had a new one. An older commit, a shortened name, and a tag or branch that changed
  in an installed project work now.
- The checksum in `iris.lock` covered git's own files, which hold times and paths, and the
  system's path separator. A git dependency could not be verified on a second machine, nor a
  package with folders on another system. Checksums cover the source only now. For a `path`
  dependency they leave out build results. Locks from older versions are still accepted where
  they were made.
- The lock held the full path of a `path` dependency. It is relative to the project now.
- After a change from `path` to `git`, an install updated what the `path` install had left. Where
  that was a link, it was the user's own repository. It is replaced by a new clone now.
- `iris pkg update NAME` reported success for a name that is not a dependency.
- An install over a git dependency that was edited in `.iris/deps` could write the checksum of the
  edited files to the lock. It names the files and stops now; `iris pkg clean` discards them.

**The short form.** `iris install` was an older, separate installer, not `iris pkg install` as the
book says. It refused dependencies in braces, wrote no lock, checked no names, and used the folder
`iris_packages`. It is the same command now. `iris install URL` still puts one package in
`iris_packages`, for a folder without an `iris.toml`.

**The manifest.** `iris pkg add` and `iris pkg remove` wrote `iris.toml` anew, without its comments,
its `authors` and any section that `iris pkg` does not use. They change the one dependency now.

**Verified** on Windows with git 2 and local repositories: `tests/pkg_git.rs`.
**Limit lifted on 2026-12-26:** a `path` dependency of a downloaded package could name
any folder that the user can read. It has to be inside that package now.

## 298. `iris bundle` deleted the folder it was given — **FIXED**

Found 2026-12-25. `iris bundle -o FOLDER`, `--install --install-dir FOLDER` and
`--uninstall --install-dir FOLDER` deleted everything in `FOLDER` first, whatever it was. The same
held for the default folder of an app with the title of another program. They now replace or
remove a folder only if it is empty or has the `app.json` of an earlier bundle of the same app.
Otherwise they stop and leave it as it is.

**Verified** on Windows: `tests/app_bundle.rs`.

## 299. Programs came without the TLS and evolution libraries — **FIXED**

Found 2026-12-25. `std.net` loads `iris_net_tls` for TLS sockets, and `std.evolve` loads
`iris_evolve_host`.

- `iris bundle` left both out. It now adds each one that the program can reach a call of.
- `iris upgrade` replaced the compiler and the UI library only. The old `iris_evolve_host`, which
  contains a whole compiler, stayed. All libraries are replaced now, also while a program has one
  open.
- The packages for Linux and macOS, and the Windows ARM64 archive, had neither library.
- `iris setup ui` installs them too, and `iris doctor` and `iris setup list` report them.
- Programs also look in `share/iris` beside the compiler's folder, and on Linux and macOS in
  `/usr/local/lib`, `/usr/share/iris` and `/usr/local/share/iris`, where the packages put them.

**Verified** on Windows: `tests/app_bundle.rs` and `tests/upgrade_logic.rs`. The package scripts
were checked for syntax, and the workflow files with the tests in `.github/scripts`.
**Limit:** no Linux or macOS package has been built or installed with this change.

## 300. `-o` could replace the source file — **FIXED**

Found 2026-12-25. `iris build app.iris -o app.iris` replaced the program's source with the binary,
and `iris docs`, `iris bindgen` and `--emit` did the same with their output. On Linux and macOS,
`iris build app` did it without `-o` for a source with no extension. All of them stop with an error
now and leave the file as it is.

On Windows, `-o app` wrote a program called `app`, which the system does not start by name. It
writes `app.exe` now.

**Verified** on Windows: `tests/dev_commands.rs`. **Limit:** the case without `-o` needs a system
where programs have no `.exe`, and has not been run.

## 301. The result of `main` was printed as raw memory — **FIXED**

Found 2026-12-25. `iris run` and `--emit eval` print what the entry function returns. In native code
a list, tuple, record, choice, option, result, map or fixed array went to the function that prints
a `str`, which showed whatever bytes were there. The interpreter printed something else again for
some of them. Both print the value's text now, as `to_str` gives it. A function, a channel or a
task has no text, and nothing is printed. A `str` result was not released, which
`IRIS_LEAK_CHECK=1` reported.

**Verified** on both backends, natively with `IRIS_LEAK_CHECK=1`: `tests/eval_results.rs`.

## 302. A closure that captures something was refused inside a returned value — **FIXED**

Found 2026-12-25. `(f, k)`, `some(f)`, `ok(f)`, a list, a map or a record with a closure `f` that uses
a variable of the function was E0202 when the function returned it. Returning `f` alone worked.

**Verified** on both backends: `tests/test_closure_results.iris`.

## 303. `iris repl` ran earlier input again — **FIXED**

Found 2026-12-25. The prompt kept the session as text and ran all of it for each new input.

- `val r = random()` had another number each time it was used, and `push(xs, 2)` or `n = n + 1` did not
  last. Input with an effect was the worst case: a file was written again with each later line.
- Many values had no output, or a wrong type in `:type` and `:env`.
- Errors named a line of the hidden program, not of the input.
- A module that was brought from a file, a record defined twice, and input over several lines often
  failed.

Variables are kept as values now, so each input runs once. A later definition replaces the earlier
one with its name. Errors point into the input. A variable that was moved is E0382, as in a file.

**Verified** on Windows: `tests/repl_interactive_evaluation_of_iris_source_lines.rs`.
**Limits:** the prompt uses the interpreter, so it is slower than native code. One input stops after
1,000,000,000 steps. A variable whose type has a `Drop` is not dropped when the session ends. A
variable that holds a borrow is computed again from its text for each input that uses it.

## 304. `iris profile` measured wrongly and lost its report — **FIXED**

Found 2026-12-25.

- The time of a function without its callees was an estimate, and could exceed what it took. The
  flame graph and the folded stacks counted calls, not time.
- Only direct calls were counted. Calls through closures, `dyn` and `impl Drop` were left out, and a
  function that calls itself counted its time several times.
- `bring "file.iris"` failed. So did a program that ran for more than 10,000,000 steps.
- A program that failed or called `exit` gave no report. Its exit status was not passed on.

All of these are measured now, and the report comes after the program ends, however it ends.

**Since 2026-12-27** the threads that a program starts are measured too. The table adds their times
to those of `main`, so a share can be above 100%, and says how many threads there were. The flame
graph and the folded stacks show them under `[threads]`.

**Verified** on Windows: `tests/profile_command.rs`.
**Limits:** it measures the interpreter, so the proportions can differ in native code. A function
whose last act is to call itself runs as a loop and counts as one call.

**Stepping backwards in a native program** (2026-12-27). GDB on Windows cannot run a program in
reverse. A program built for a debugging session now numbers its source lines as they begin, and
`iris dap` goes back by running it again, in a second GDB, up to the line before. That took 0.4 to
0.5 s a step for a small program. `stepBack` goes to the line before in the same function or its
caller, `reverseContinue` to the breakpoint before, also a conditional one. Variables are as they
were then, and nothing is printed twice: `tests/dap_native.rs`.
**Limits:** what the program does outside itself (files, sockets, processes) is done once more. If
it then takes another way, because of the time, a network or the order of its threads, the session
says so. A value that was changed in the debugger is not changed again, and hit counts begin anew.
Only the first thread can go back, and not in a process that the session was attached to. Tested
with GDB on Windows; `lldb-dap` still depends on its own support for reverse execution.

## 305. A closed output stopped `iris` with an internal error — **FIXED**

Found 2026-12-25. `iris --emit ir app.iris | head -1` ended with a Rust panic message once `head` had
what it needed. `iris` now ends without a message and with status 141, as other command-line
programs do.

**Verified** on Windows: `tests/dev_commands.rs`.

## 306. Words and types of other languages had misleading errors — **FIXED**

Found 2026-12-25.

- `import`, `struct`, `enum`, `class`, `interface`, `namespace` and similar words at the start of a
  definition gave an error about the next word. The error now names the IRIS word, with a fix
  where one word can replace the other.
- `i16` and `u16` were accepted as names of types although IRIS has no such types. They are E0111 now,
  with `i32` and `u32` as the suggestion.

**Verified:** `tests/diagnostics/foreign_*.iris` and `tests/diagnostics/unknown_type_i16.iris`.

## 307. Errors about files left out the file — **FIXED**

Found 2026-12-25.

- `iris run`, `build`, `profile`, `embedded` and `--emit` said that "the specified file" was not found
  without naming it. The same held for a file that is not UTF-8 text, also when another file
  brings it.
- `iris bundle FILE` bundled the entry of the project when `FILE` did not exist, and `main.iris` when
  `iris.toml` could not be read. Both are errors now.
- `iris bug-report` wrote the user's home folder, and so often the user's name, into files that are made
  to be shared. It writes `~` now. The program's own source is copied as it is.
- `iris pkg help` printed to the error stream.

**Verified** on Windows: `tests/dev_commands.rs`, `tests/app_bundle.rs` and `tests/pkg_git.rs`.

## 308. Programs with a user interface took gigabytes to compile — **FIXED**

Found 2026-12-25. The compiler gives every value its type, and each copy of a record type copied all its
fields, with the fields of the records in them. The copies share one list now.

Measured on one Windows machine with a test build of the compiler, over 384 programs from `tests/`,
`projects/` and `examples/`: 96 s instead of 230 s in total, and at most 337 MB instead of 1,977 MB.
`projects/day_trader` went from 12.2 s and 1,977 MB to 4.8 s and 318 MB. The IR of all programs is the
same as before, except for the order that #309 describes.

## 309. Building a program twice could give two different outputs — **FIXED**

Found 2026-12-25. When a function called several instances of generic functions over containers
(`def ident[F[_], T](c: F<T>) -> F<T>`), the instances came out in another order in each run of the
compiler. The program did the same, but its bytes differed. They follow the order of the calls now.

**Verified** on Windows: `tests/reproducible_output.rs` compiles 29 programs five times each.

## 310. A message of several lines lost its end and its position — **FIXED**

Found 2026-12-25. When a native program stopped with `panic("one\ntwo")`, or with an `assert` that has
such a message, `iris run` and `--emit eval` showed the first line only, without the position in the
source. The program on its own and the interpreter showed all of it.

**Verified** on both backends: `tests/runtime_errors/several_lines.iris`.

## 311. Records and choices became numbers in JSON — **FIXED**

Found 2026-12-24, changed 2026-12-25. `json_stringify(User { name: "Ada", age: 36 })` gave
`{"0":"Ada","1":36}`, and a choice named its variant by number. A field added in the middle of a
record changed the meaning of everything saved before. Records use their field names now, and
choices the name of the variant: `{"name":"Ada","age":36}` and `{"tag":"Circle","fields":[2.0]}`.
Renaming a field or a variant therefore changes the JSON.

**Verified** on both backends: `tests/cases/json_text.txt`, `tests/test_json_auto.iris`.

## 312. TensorFlow models got the wrong inputs and gave wrong numbers — **FIXED**

Found 2026-12-25, when the library was first at hand.

- IRIS took the last placeholder and the last result of the graph as input and output. Models with
  several of them, or with variables, got the wrong ones or did not run. It reads the signature of the
  model now, and takes inputs and outputs in the order of their names.
- Every output was read as 32-bit floats. Integers, booleans and 64-bit floats came out as other
  numbers, partly from memory after the result. They are converted now; text is refused.
- Inputs beyond the first were left out without a message. The number has to match now.
- Runs of one model in several threads shared one error status.

**Verified** on Windows on both backends with TensorFlow 2.18.1: `tests/ml_libraries.rs`, with four of
TensorFlow's own sample models. **Limits:** inputs are 32-bit floats, and only one signature is used.

## 313. LibTorch models ran in training mode — **FIXED**

Found 2026-12-25.

- A model saved while training kept dropping values at random during inference. Models run in
  evaluation mode now, and in training mode only during a training step.
- A training target of another shape was stretched to fit, so the model learned something else. It is
  refused, and the weights stay as they are.
- In the interpreter, a training step that failed had the loss 0. It is `NaN`, as in native code.
- A model whose file name has letters outside the Windows code page did not load.
- When two threads used LibTorch first at the same time, one could see half of the plugin's functions.

**Verified** on Windows on both backends with LibTorch 2.1.0: 200 training steps agree with gradients
worked out by hand (`tests/ml_libraries.rs`). The race between two threads was found by reading, and
has no test.

## 314. A model could not take a single number — **FIXED**

Found 2026-12-25. A tensor without dimensions, `tensor_pair([2.0], [])` with a `list<i64>`, gave an empty
answer in native code for all three libraries, without a message. The interpreter accepted it.

**Verified** on both backends: `tests/fixtures/ml/tensorflow_models.iris`.

## 315. The old ONNX Runtime of Windows was preferred to an installed one — **FIXED**

Found 2026-12-25. Windows 11 has an ONNX Runtime of its own, 1.17 on the test computer. Windows finds it
before any copy on `PATH`, and IRIS looked in `C:\onnxruntime\lib` last, so a current version there was
never used and newer models did not load. IRIS uses the installed copy now, if the user or an
administrator owns the file. Without that condition, any user of a shared computer could have placed a
library in `C:\` for the others to run.

**Verified** on Windows with ONNX Runtime 1.26.0 in `C:\onnxruntime`: `tests/ml_libraries.rs` loads
models that 1.17 refuses. The refusal of a file with another owner was read, not run.

## 316. Memory corruption when a host's threads call IRIS — **FIXED**

Found 2026-12-25. The runtime leaves out its locks until a program starts a thread. Two hosts start threads
without its knowledge:

- **Libraries from `iris build --shared`.** Eight Python threads that called one through `ctypes` got wrong
  text and access violations within seconds.
- **The interpreter**, in programs that run models from several `spawn` blocks: wrong results and a crash
  (0xC0000005).

Both lock from the first call now.

**Verified** on Windows: `host_threads_may_call_at_the_same_time` in `tests/shared_library_build.rs`,
`threads_share_the_runtime` in `src/runtime_bindings.rs`, and the threaded parts of `tests/ml_libraries.rs`.

## 317. Programs that checked nothing — **FIXED**

Found 2026-12-24. Thirteen `main` functions in `projects/`, `examples/` and `tools/` had no assertion.
All check their results now. The board programs do it while compiling, so nothing is added to their code
but a call. Three findings:

- `projects/self_evolving_scanner` lost every TXT record on Windows, where `nslookup` prints the text two
  lines below its name. It records them now.
- `tools/neural_dialogue/train_lm.iris` claimed to train by backpropagation through time. It is a model of
  word pairs. It says so, and compares its loss with the lowest that the data allows.
- `tools/conversational_evolution/conversational_organism.iris` called a fixed table of replies an evolved
  organism.

**Verified:** all run, natively and in the interpreter where they are not made for a board. `mt5_signal` was
run on made-up prices, the DNS programs against `example.com`.

## 318. ONNX Runtime complained about API versions — **FIXED**

Found 2026-12-25 by a user, whose program printed "The requested API version [24] is not available" and
six more lines like it. IRIS asked the library for its newest API first and then for each older one.
ONNX Runtime 1.17, the copy that comes with Windows 11, prints an error for each version it does not
have. IRIS asks for the library's own version first now. The user interface library had two more faults:

- It still preferred the copy of Windows to an installed one. It follows the order of #315 now, with the
  same condition on the owner of the file.
- It loaded ONNX Runtime and a model that finds people whenever a camera was opened. It does so now when a
  program first asks for people in the picture (`iris_ui_camera_neural_dets`), so that call takes longer
  and opening a camera takes less time.

**Verified** on Windows: with 1.17.1 the old code printed 9 lines and the new code none; with 1.26.0 neither
did (`onnx_works_quietly_with_the_old_copy_of_windows` in `tests/ml_libraries.rs`, and the unit tests of
`crates/iris_ui_host/src/neural.rs`). No camera was opened for this check.

## 319. Starting a program took seconds — **FIXED**

Found 2026-12-25: seconds passed between F5 and the first line of a program. Every start read, checked and
compiled the whole program and all library functions that it could reach, and linked it again.

| Milliseconds until a program has ended (Windows, 8 cores) | Before | After |
|---|---|---|
| Small program, first start | 2,659 | 683 |
| Small program, started again | 1,570 | 24 |
| `round_tracker` as it was then, first start | 7,086 | 4,882 |
| `round_tracker`, started again | 3,915 | 269 |
| F5 in the editor until the first output | 3,040 | 1,000 |

A finished program is kept in `~/.iris/cache/runs` and used again as long as its files, its libraries, the
options and the compiler are the same. Large programs are compiled in several parts at the same time, and
library functions that nothing calls are not compiled. What was found on the way:

- The cache of compiled objects had no limit in size, and a file could be read while another run wrote it.
  It is limited to 512 MB now and
  the programs to 400 MB, and files appear in one step.
- `--no-cache` had no effect on `iris run`.
- Ending `iris run` left the program running.
- Text without a line break stayed in a buffer when the output was not a terminal, so it never appeared
  in the editor.

**Limits:** the first start of a new program is still the slow one. A part of it is Windows checking the new file
(about 0.7 s on the test computer), which IRIS cannot avoid.

**Verified** on Windows: `tests/quick_start.rs`.

## 320. The editor extension knew too little, and some of it was wrong — **FIXED**

Found 2026-12-25, extension 1.2.0:

- Completion, hover and "go to definition" knew no function of the standard library.
- Many snippets did not compile; 61 of 129 were rewritten.
- "Generate Documentation" showed raw HTML.
- F5 always started the debugger, which interprets the program, even without a breakpoint.

**Verified** with extension 1.3.0: `tests/editor_extension.rs` compiles all snippets and compares the extension's
word lists with the compiler; `npm run test:host` starts VS Code and runs F5, completion and definitions.

## 321. Calls into other libraries: crashes and wrong numbers — **FIXED**

Found 2026-12-25 in `std.ffi` and the built-in functions under it:

| Program | Before | Now |
|---|---|---|
| Two `spawn` blocks that use memory cells (`out_new`) | access violation | works |
| `out_i64(cell, 2305843009213693951)` | read outside the cell | 0, as for any index outside |
| `ffi_call_f64(m, "sqrt", 144.0)`, the example of the language reference | 0 or garbage | 12 |
| `ffi_call_args(..)` in native code | did not link | works |
| A C function that returns the `int` -1 | 4294967295 | -1 with `c_call_i32` |
| A function that the library does not have | -1, 0.0 or "", like a real answer | `lib_has`, and an error from `c_call_*` |

C passes a `double` in another register than a whole number. IRIS passed everything as whole numbers. The type of
the argument decides now, and `CArg` in `std.ffi` names it where IRIS has no such type.

A C function that relied on the old way, and took the bits of an `f64` as an `int64_t`, has to be changed. In this
repository only the ROS 2 bridge did; `std.ros2` sends it the bits itself now.

**Limits:** `call_i64` still reads the whole register, because it cannot know that the function returns an `int`:
use `c_call_i32` for one that does. The code for Linux, macOS and 64-bit ARM is written but has not run.

**Verified** on Windows on both backends: `tests/test_ffi_full.iris`, `tests/test_ffi_out_cells.iris`, and with ROS 2
Humble `tests/ros2_live.rs`.

## 322. The small camera picture was noisier than it had to be — **FIXED**

Found 2026-12-25. `ui_native_camera_sample_grid` shrinks a camera picture. It took four points for each cell of the
grid, of about 44 at 1280 by 720, so most of the noise stayed. It takes the mean of all of them now.

**Verified** with pictures of known content: `crates/iris_ui_host/src/camera.rs`. No camera was opened.

## 323. Assigning to a captured variable changes the closure's copy, without a word — **FIXED**

Found 2026-12-26. A closure, a `spawn` block and a `par for` work on copies of the variables around them, so
`each(xs, |x: f64| { sum = sum + x })` leaves the `sum` outside as it was. That is the rule of the language, but nothing
said so. The compiler now warns (**W0005**) at the line of the write and names the variable. The program is still built.
To give a result back, use a loop, return the value or pass a `&mut` parameter. If the copy is meant, name it inside the
closure: `var sum = sum`. Tests: `tests/copied_writes.rs`.

## 324. `val b = a & 3` gave `a`, without a word — **FIXED**

Found 2026-12-26 while checking the examples of the [book](BOOK.md). IRIS has no operator `&` between two values. The
parser ended the statement before the `&` and read `&3` as the next one:

| Program | Before | Now |
|---|---|---|
| `val b = a & 3` | `b` is `a` | error E0005: use `band(a, 3)` |
| `val b = a 3`, `return a 3` | the `3` is dropped | error E0005 |
| `val b = a println("x")` | runs both | error E0005: a `;` or a new line is missing |

The [language reference](SPEC.md) always asked for a `;` between two statements on one line; now the compiler does too.
A program without it has to be changed. In this repository, 2 of 546 programs were.

**Verified:** `tests/diagnostics/bitwise_and.iris`, `bitwise_and_in_condition.iris` and
`two_statements_on_a_line.iris`, and the parser tests in `src/parser/parse.rs`.

## 325. Writing a field of a record is slow in a tight loop — **FIXED**

Found 2026-12-26 with the benchmarks. The result was right, but `r.x = v` made a new record with the changed field, which
costs a memory allocation. Native code now writes into the record itself when nothing else can see it. Nanoseconds per
write on the development computer:

| Record | Before | Now |
| --- | --- | --- |
| Local variable | 18 | 2 |
| Through a `&mut` parameter | 92 | 6 to 7 |
| With text or a list among its fields | 193 | 21 |
| Element of a list | 178 | 77 |

**Limit:** a record that something else still holds is copied as before. The interpreter always copies. Tests:
`tests/field_writes.rs`, `tests/test_field_writes.iris`.

Reading a list through a `&mut` parameter was slow for a similar reason, and no longer is: 20 million reads took
447 ms and take 12 ms.

## 326. Writes and comparisons that were silently wrong — **FIXED**

Found 2026-12-26 while working on #323, #325 and the limits below. All of them compiled without a word:

- `r.arr[i] = v` for a fixed array in a record was lost inside a loop, `if` or `when`, or stopped with E0900.
- A closure that captured a `[str; N]` saw later writes to the variable outside.
- `xs == ys`, evaluated twice for lists that changed in between, gave the first answer again.
- The interpreter lost writes through a slice.

## 327. Files that work alone but not when another file brings them — **FIXED**

Found 2026-12-26 with a stress test: for each library module, a program that declares every name the module uses.

- **Extension calls.** A file with `def twice(x: i64)` that calls `4.twice()` ran on its own. Brought by another file it was refused (E0117).
- **Built-ins in methods.** A program with a function called `list_len`, `replace` or `clone` broke every brought file whose methods, or `x.replace(..)` calls, use the built-in of that name. #199 had fixed this for functions only.
- **Types of files further down.** A brought file that uses a type which one of its own files brings got the program's type of the same name.
- **Methods for a brought trait.** In the program's `impl Shape for Box`, a bare name meant the brought file's function, not the program's.

All four follow the file the code is written in now.

**Verified** on both backends with four programs in `tests/cases/names_across_files.txt`.

## 328. Threads that share a list or program state crashed — **FIXED**

Found 2026-12-26 while checking the limits of #24 and #73. All of these programs were accepted without a word:

- **Reading one list in a `par for`.** `list_slice`, `list_concat`, `==` and others turn a list of numbers into another form on their first use. Several threads did so at the same time. Of 8 runs of two small programs, 5 gave wrong elements, crashed or hung. Maps of whole numbers leaked in the same way.
- **Changing program state from threads.** A `par for`, or a function that a `spawn` calls, that pushes to a top-level list crashed or hung in 10 of 10 runs.
- **Waiting for program state.** `while !stop {}` never saw another thread's `stop = true`: native code read it once.
- **`list_insert` and `list_remove` through a `&` borrow** were not seen as changes, in a `par for` either.
- **The interpreter gave state its first value at the first use,** which two threads could do together. It does so before `main` now, as native code does.

**Fixed:** one thread makes the other form of a list, and the numbers stay where they are until the list goes. Program state that one thread changes while another may use it is E0108. "While" is all code after the start of the thread, up to a `task_group_join`, or a `recv` if the thread sends something. **This refuses programs** that did it. An `atomic`, a `mutex` or a channel is what to use, and `mutex_new(list())` takes its type from the annotation now.

**Verified** on both backends: `tests/test_shared_reads.iris`, `tests/cases/thread_state.txt` and `tests/cases/parallel_writes.txt`. No program in this repository is newly refused.
**Limits:** a change made in a `drop` is not seen, nor one by a closure that reaches the thread through a list, a record or a channel. `n = n + 1` for a number of the state is found; `if n < 5 { n = 5 }` in two threads is not.

## 329. Changes to what a pattern or a loop finds through `&mut` were lost — **FIXED**

Found 2026-12-28 in a window that kept its connection in an `option`:

```iris
if let some(c) = &mut app.cable { c.socket = 7 }
```

`app.cable` stayed as it was, on both backends and without a warning. The pattern took the part out of a copy, and the change went to that. The same happened in `when` and `while let`, with every kind of pattern, in `for c in &mut xs { c.n = 9 }`, and when the name was passed on with `&mut c`. `f(&mut (*p).part)` lost its change, too, where `f(&mut p.part)` kept it.

**Fixed:** a name that is changed there is another name for its place in the value, as `r` is after `val r = &mut h.n` (`compiler::kept_parts`). The payload of a variant is a place like a field. A name that is only read is what it was, so programs without such changes compile to the same code. `*n = 5` for a number and `f(c)` for a function with a `&mut` parameter were refused and are accepted.

**Limits:** a closure or a thread cannot use such a name (E0128). A part with a destructor cannot be changed and given away in the same arm (E0507). A change after the value has become another variant stops the program (E0406), it is not found when compiling. `..rest` of a list pattern is a list of its own, as before. `val (a, b) = &mut pair` is refused (E0124).

**Verified** on both backends, with destructors and for leaks: `tests/cases/changed_in_patterns.txt`. No program in this repository relied on the old behaviour.

## 330. A candidate that had learned the cases by heart passed all seven gates — **FIXED**

Found 2026-12-29. A cart controller that was a table of the 25 given cases, and pushed to the left everywhere else, had a perfect score in the shadow canary. `iris evolve-live` promoted it, the cart ended 66 m from its target, and nothing undid that, because each force was within the rating. Three things were missing: tasks that a candidate cannot know, a look at the result instead of the single answers, and an undo when the result gets worse.

**Fixed:** [judging by the result](governed-evolution.md#judging-by-the-result). `evolve-live` makes each candidate drive from 16 fresh random places to random targets, and lets the replaced controller go on beside the real one after a swap. The other commands and `std.evolve` take a judge, a program that sets such tasks.

**Measured** on the cart: the table was refused in 40 of 40 runs. In 209 runs that swapped in a better controller, with random targets, none was undone without reason. `lqr_with_gap.iris`, which has a rare fault, was refused in 35 of 600 runs and undone in the other 565.

**Limits:** without `--judge`, `iris evolve`, `evolve-search --promote` and `evolve-serve` still know a candidate only by the given cases; the first two say so. A fault that is rare enough can pass the trials: see `lqr_with_gap.iris` in `projects/evolving_cart_controller`, which the watch after the swap finds. A service cannot tell a worse version from harder requests. Trials run in the interpreter, also with `--validate sandbox`.

**Verified** in `tests/evolution_judge.rs`, `tests/evolve_live_cli.rs`, `tests/evolution_cli.rs` and `tests/std_evolve_module.rs`, and with a ROS 2 robot in `tests/evolving_turtle.rs`.

## 331. Small obstacles for a new program — **FIXED**

Found 2026-12-29 by writing an accounting program from the documentation alone:

- **`impl Ord` with only `lt`** gave `a < b`, but `a > b`, `a <= b` and `a >= b` were refused: "has no order, so no `<` or `>`". They follow from `lt` now, unless the `impl` has methods for them.
- **A false warning E0308.** The effects of `pair()` were not counted in `pair().0`, so a function without an `effect` clause was warned about its own body.
- **A quote inside the braces of an f-string** ends the text. The error stood at the next word and spoke of a missing `;`. It names the open brace now, and `f"{x"` is refused. Braces inside of the braces work, as in `f"{if n > 2 { 1 } else { 0 }}"`; the first `}` ended the expression before.
- **Files and the time of day.** `std.fs` could not move, rename or delete a file, and every time was UTC. It has `move_file`, `replace_file` and `delete_file` now, and `std.time` has `local_now`, `local_datetime` and `zone_minutes` (`tests/cases/files.txt`, `tests/time_zone.rs`).

**Verified** in `tests/cases/operators.txt`, `tests/cases/text.txt` and `src/pass/effect_checker.rs`.
A result without a value (`result<unit, E>`) could not be made; since 2026-12-30 `ok(())` does it (#333).
**Still open from the same attempt:** `iris test` compiles the program once for every test, and prints colour codes into a pipe.

## 332. `2 ** 3` was 6 — **FIXED**

Found 2026-12-29 by writing what programmers know from Python ([issue 30](https://github.com/Eclipse-Softworks/IRIS/issues/30)).
`**` was read as `*` and a dereference, and `*3` is 3. So a power gave a product, without an error
or a warning. Two stars without a space between them are refused after a value now, with a hint to
`pow(x, y)`. `a * *b`, `**q` at the start of an expression and `*p = 2 * *p` work as before.

**Verified** in `tests/diagnostics/python_power.iris`, `python_power_without_spaces.iris`,
`python_power_in_text.iris` and `ok_star_dereference.iris`.

## 333. `unit` was a type without a value — **FIXED**

`result<unit, str>` was accepted as a type, but `ok(())` was a syntax error, so functions that only
succeed or fail returned a number nobody needed. Found by writing an accounting program (#331).

- `()` is a value and a pattern now. `()` and `unit` are one type; they were two that did not fit.
- `err(e)` in a function that gives `result<unit, E>` was refused with E0207: the checker did not
  pass `unit` on.
- Native code wrote `ok(<val:22>)` for such a result. Both backends write `ok(unit)`.
- The interpreter could not compare two `unit` values.

**Verified** in `tests/cases/nothing.txt`, on both backends.

## 334. Errors that disappeared — **FIXED**

Found 2026-12-30 by trying what newcomers expect:

- **A `main` that returned an `err`** ended with exit code 0 and wrote nothing. It writes
  `error: ` and the error to standard error now, and ends with 1, also with `--emit eval`.
- **A `main` that returned text, a list, a record or `true`** ended the program with a random exit
  code, or with 1 for `true`. Only a whole number is an exit code now; anything else is 0.
- **An `async def main`** never ran: the program ended at once, without a word. That is an error
  now (E0133), and so is a `main` with parameters, which got random values.
- **A `result` that nobody looked at** was dropped without a word. That is a warning now (W0007),
  in the editor, too. 816 files of IRIS code had six such places. One was a mistake: the gateway in
  `projects/async_gateway` counted an answer that it could not send.
- **`einsum` accepted matrices that do not fit,** as 2x3 and 4x5 for `ij,jk->ik`, although the
  specification says that shapes are checked. Sizes that are written as numbers are compared now
  (E0204). One that is only a name (`N`) is not known until the program runs.
- **`iris test` passed over functions with `@test`** and reported success. They are reported as
  not run now. A test that returns `ok(())` passes; before, every test with a `result` failed.

**Verified** in `tests/unseen_errors.rs` and `tests/diagnostics/einsum_sizes.iris`.

## 335. The editor was slow in larger programs and could not find much — **FIXED**

Found 2026-12-30 with a project of several files that uses `std.ui`:

- **Every version of the text was checked, one after another,** and nothing was answered meanwhile.
  Ten quick letters in `main.iris` of an accounting program meant about 18 s without suggestions.
  A check runs in a thread of its own now, only for the newest text, and suggestions come in 0.01 s.
- **A check did much work twice.** One change took 1.84 s and takes 0.52 s (release build).
- **No search over the project** and no way from a trait to its implementations.
- **After a dot only fields were offered,** no methods and no variants.
- **Go to Definition into another file** gave `file:///?/C:/…` on Windows, which opens nothing.
- **In a folder with a letter such as `é`** every `bring` of an own file was an error (E0500) in the
  editor: `%C3%A9` was read as two letters.
- **The debugger** showed the element of a `for` loop under a helper's name, and stopped in the body
  of a loop before the loop began.

The errors in the editor are the same as those of `iris check`: compared for 861 files, 132 of them with
errors. **Verified** in `tests/lsp_server.rs`, `tests/dap_trace.rs` and the tests in `src/lsp/`.

## RC1 capability boundaries (2026-09-01)

The following are deliberate supported boundaries rather than silent stubs:

- `std.meta` uses the existing Rust compiler as its single type authority.
  Compiler/interpreter-host execution supports analysis, IR emission, and
  checked edits; standalone native binaries report the service unavailable.
- HTTPS and remote LLM calls are verified through WinHTTP on Windows with normal
  system certificate validation. Linux and macOS use the system's OpenSSL and
  check the certificate and host name (#277); this has not run on those systems.
- Local ONNX/PyTorch/TensorFlow model lifecycle APIs are real host integrations,
  but successful inference or training requires the matching SDK, shared
  libraries, and a compatible model. Pure registry/health/degradation behavior
  is tested without external SDKs.
- `evolve-unrestricted` is intentionally unsafe. It omits constitutions,
  canaries, capability/effect policies, resource gates, sandboxing and audit.
  It retains compiler, manifest, ABI, materialization, atomicity, lease and
  rollback checks only. Use governed `iris evolve` when those safety properties
  are required.
- `async def` returns a `task<T>` run by a cooperative executor on the calling
  thread (see #72). `spawn` and task groups use a bounded fixed executor.
  `task_group_join` closes the group and waits while helping queued jobs;
  `task_group_cancel` is cooperative, so queued tasks skip their body at entry
  and running CPU tasks should poll `cancellation_requested()`. The reference
  interpreter preserves the same observable result/cancellation semantics while
  using managed host join handles internally.
- The interpreter is the reference backend, not the fast one. Measured
  2026-12-27 on Windows with release builds (best of several runs, same
  output on every backend). The interpreter's times include compiling the
  program; a native program needs about 0.01 s just to start:

  | Program | Interpreter before | Interpreter now | Native |
  |---|---|---|---|
  | 1,000,000-iteration arithmetic loop | 0.76 s | 0.04 s | 0.01 s |
  | `fib(24)` (about 75,000 calls) | 0.15 s | 0.02 s | 0.01 s |
  | 200,000 list pushes and reads, 20,000 map writes, 2,000 string appends | 0.25 s | 0.05 s | 0.01 s |
  | `projects/gridworld_inference/run.iris` | 1.48 s | 0.44 s | 0.02 s |

  Since 2026-12-27 each function is translated once, and its `i64`, `f64` and
  `bool` values are kept in an array of words (`src/interp/fast.rs`). A program
  that works with text, records or maps gains less, and a function that records
  gradients with `tape` runs at the old speed. For anything
  performance-sensitive use native code (`iris run`, `iris build`), and use a
  release build of `iris` for interpreted runs: a debug build is about ten times
  slower.
