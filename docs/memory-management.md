# Memory Management in IRIS

IRIS native code uses reference counting, cycle collection and optional frame pools. The compiler and runtime share responsibility for heap memory through three layers.

1. **Unified 16-Byte Aligned Allocator & Inline Headers** (`src/runtime/iris_runtime.c`, `src/runtime/iris_runtime.h`)
2. **Uniform `+1` SSA Reference Counting & Cycle Collection** (`src/pass/gc_annotate.rs`, `src/codegen/llvm_ir.rs`, `src/codegen/llvm_orc.rs`)
3. **Deterministic RAII `Drop` Elaboration & Affine Ownership** (`src/lower/`, `src/pass/cfg_borrow_checker.rs`, `src/pass/drop_elaboration.rs`)

---

## 1. Inline `IrisAllocHeader` & 64-Shard Membership Set

Every runtime heap allocation from `xmalloc` / `xcalloc` / `xrealloc` / `iris_alloc_bytes` allocates a 16-byte-aligned `IrisAllocHeader` directly ahead of the user payload pointer:

- `rc`: Reference count (`rc == 1` on first retain; `immortal == 1` for interned/static string literals so `iris_retain_kind` / `iris_release_kind` return immediately).
- `kind`: Concrete `IRIS_RC_*` destructor tag:
  - `IRIS_RC_BOXED` (0) — tagged `IrisVal*` boxes (`tuple`, closure, payload `choice` enum, boxed scalars/wrappers)
  - `IRIS_RC_STR` (1) — heap `char*` buffers
  - `IRIS_RC_LIST` (2), `IRIS_RC_MAP` (3), `IRIS_RC_OPTION` (4), `IRIS_RC_RESULT` (5)
  - `IRIS_RC_CHAN` (6), `IRIS_RC_ATOMIC` (7), `IRIS_RC_MUTEX` (8)
  - `IRIS_RC_GRAD` (9), `IRIS_RC_SPARSE` (10), `IRIS_RC_TASK_GROUP` (11), `IRIS_RC_WEAK_REF` (12)
  - `IRIS_RC_NATIVE_OBJECT` (13) — nominal `record`s and `dyn Trait` fat pointers with inline `drop_fn`
  - `IRIS_RC_TENSOR` (14) — `IrisTensor` handles and buffers (`iris_tensor_free`)
  - `IRIS_RC_TASK` (15) — `IrisTask` async coroutines (`iris_async_release` / atomic `refs`)
- `drop_fn`: Optional native destructor stored inline in the header (`iris_trait_object_drop` for `dyn Trait`, `__iris_native_drop_<hash>` for nominal records).
- `weak_refs`: Singly linked list of weak references invalidated atomically when the target is freed.

Live heap pointers are tracked in a 64-shard `alloc_shards` open-addressed pointer set (replacing legacy global `ds_slots`, `rc_table`, and `native_drop_slots` hash tables), removing global mutex bottlenecks while safely distinguishing foreign C pointers, static string literals, and list-chunk arena `IrisVal` slots (`IRIS_VFLAG_ARENA` on `IrisVal.vflags`).

---

## 2. Uniform `+1` SSA Reference Counting (`GcAnnotatePass`)

`GcAnnotatePass` enforces a uniform `+1` ownership invariant for every heap-typed SSA value:

- **Full type coverage**: tracks `str`, `list<T>`, `map<K, V>`, `option<T>`, `result<T, E>`, `chan<T>`, `atomic<T>`, `mutex<T>`, `grad<T>`, `sparse<T>`, `task_group`, `weak_ref<T>`, nominal `record`s, `dyn Trait`, non-unit `tuple`s, closures (`Fn`), payload `choice` enums, non-scalar fixed arrays, `tensor`, and `task<T>`.
- **Callee `+1` convention**: IRIS functions retain their heap parameters on entry (exempting `__poll_*` param 0, which borrows the executor's task pointer) and transfer `+1` owned return values to callers. Callers take direct ownership of `+1` results from module calls, `CallClosure`, `DynCall`, `ListPop`, `ChanRecv`, `AtomicLoad`, `map_entries`, and async task constructors without double-retaining.
- **Exact intra-block last-use & critical-edge `Release`**:
  - Non-escaping values are released immediately after their last instruction use within a block (after any post-instruction `Retain`s on extracted children or struct/trait-object stores).
  - Mutable local `CellNew` / `CellStore` slots and module `state` globals use retain-before-release swaps and release on function return.
  - Temporary `IrisVal*` boxes created by `MapSet`/`MapGet`/`MapContains`/`MapRemove` (plus zero-box `iris_map_*_str` string-key fast paths), `ListContains`, `Print`, `json_stringify`, `map_entries`, `ListPop` (`iris_unbox_pop_ptr`), and `ChanRecv` are freed immediately after use.
  - Conditional/switch branches insert trampoline `Release`/`Retain` edge blocks when a value dies along one arm only.
- **Bacon–Rajan cycle collection**: uses a dynamically grown `possible_roots` buffer (no fixed overflow cap) and traverses `IrisList`, `IrisMap`, `IrisOption`, `IrisResult`, `IrisClosure`, `IrisEnum` (`IRIS_TAG_ENUM`), `IrisMutex`, `IrisTraitObject`, and native records.

---

## 3. Deterministic RAII `Drop` and affine ownership

Types implementing `trait Drop` run deterministic destructors at:
- Lexical `{ ... }` block exit (`exit_drop_scope_with_drops`)
- Variable reassignment (`var r = ...; r = next` drops old `r` before overwriting)
- Loop iteration boundaries and early `break` / `continue` exits (`emit_drops_since`)
- Explicit `return`, `?` propagation, and tail-expression returns

The order:

- Variables are dropped last to first, and the parts of a value first to last.
- A temporary passed to a call by reference is dropped right after the call. The value of a statement that nothing uses is dropped right after the statement. `val _ = make()` keeps the value to the end of the block.
- Assigning to a variable or a field drops the old value before the new one is stored.
- The parts that a `when` or `if let` arm names of a temporary are dropped where the arm ends, first to last. Of a variable, only the parts that the arm changes, lends with `&mut` or gives away leave it; the rest is dropped with the variable. Of a variable matched with `&mut`, a part stays in it when the arm changes it, and is dropped with it.
- The names of `val (a, b) = pair` are variables: `b` is dropped before `a`.

`src/pass/owned_drops.rs` decides on every way through a function which value is still there. Where that differs between the ways that meet, it keeps a flag on the stack, so `drop` runs once for each value and never for one that was given away.

IRIS applies affine ownership to user code in the CLI, REPL and compiler library. Passing a non-`Copy` value into an owned parameter transfers it. Reading that value again produces `E0382`. The CLI still accepts `--strict-ownership`. Neither `IRIS_STRICT_OWNERSHIP=0` nor `IRIS_STRICT_RECORD_OWNERSHIP` changes the rules.

Use a shared parameter for a reader. Return updated state to its owner or use an exclusive borrow for an in-place edit. Only clone when an independent copy makes sense.

```iris
def total(xs: &list<i64>) -> i64 {
    return list_len(xs)
}

def main() -> i64 {
    val xs = list(10, 20)
    assert(total(xs) == 2)
    assert(list_get(xs, 0) == 10)
    return 0
}
```

Each declaration inside a loop creates a fresh owner on the next iteration. Moving an outer value in the loop still requires reinitialization before reuse. Moving one tuple field leaves disjoint fields accessible.

Channels, atomics, mutexes and task groups share runtime handles. Local task handles support repeated awaits. A handle does not make its payload copyable.

- **Opt-in bitwise `Copy`**: Plain data records without heap-managed fields or `Drop` destructors can be declared `copy record Point { x: f64, y: f64 }`. Declaring `copy record` on a type with non-`Copy` fields or a `Drop` impl is rejected at compile time with `E0204`.
- **Shared and mutable borrows** allow functions and methods to use a value without taking ownership. A shared borrow permits reads. An exclusive borrow permits writes for the duration of the loan.
- **Explicit deep copy (`.clone()`)**: Non-`Copy` values (`str`, `list<T>`, `map<K, V>`, `option<T>`, `result<T, E>`, payload `choice` enums, tuples/arrays, and non-`Drop` records) expose `.clone()` via shared borrow (without moving the receiver). Records with `impl Drop` require an explicit user `clone` method (`E0277` otherwise).
- **Diagnostics & stdlib isolation**: Move/use-after-move diagnostics (`E0382`) suggest `&var` borrows, `var.clone()`, or `copy record`. The compiler checks user calls against the parameter modes exported by embedded standard library modules. Embedded implementations retain their existing internal ownership rules. Ordinary imported user files remain subject to move checks.

### Borrow and worker diagnostics

| Code | Example | How to resolve it |
| --- | --- | --- |
| `E0101` | Passing a plain list or an incompatible reference to a parameter declared as `&mut list<i64>` | Supply an exclusive reference of the declared type. |
| `E0382` | Passing the same mutable reference twice in a call, or reusing a list after transferring it to a worker | Pass distinct references, split the call, or transfer a separate owned copy. |
| `E0507` | Moving a non-copyable payload out of a shared reference | Pass a shared reference to a reader or clone the payload first. |
| `E0509` | Moving a field out of a record that has `impl Drop` | Clone the field, or move the whole record. |
| `E0597` | A closure or task that is returned or stored borrows a value that is dropped first | Move the value into the closure (`move |x| ..`), or keep the owner alive as long. |
| `E0596` | Calling `push` through a shared list reference, including through a borrowed record field | Use an exclusive reference or mutate a separate owned value. |
| `E0373` | A spawned worker captures a borrowed value directly or inside a closure | Prepare an owned value before spawning or send owned data through a channel. |
| `E0515` | Returning a reference to local storage or constructing a record with a mutable reference field | Return an owned value or forward a reference supplied by the caller. Store owned fields. |
| `E0108` | Parallel iterations could mutate the same captured storage | Work on local data or use a synchronized handle. |

Both ownership modes check explicit shared and mutable references. The compiler follows references through control-flow joins, projections, captures and calls to known functions. A returned mutable reference keeps its input borrowed until its last use. If a function can return several different inputs, the caller must leave all of them available for the duration of that borrow. Two mutable arguments must refer to disjoint storage even when one comes from a helper call.

```iris
def forward(a: &mut i64) -> &mut i64 { return a }
def main() -> i64 {
    var x = 1;
    val p = forward(&mut x);
    val old = *p;
    x = 3;
    return old + x
}
```

Moving the assignment above the last read of `*p` produces `E0382`. Mutable references in record fields are rejected at construction because IRIS has no lifetime declaration for a stored field. The analysis can conservatively combine origins at a branch or in an aggregate.

Strict mode additionally transfers ownership of ordinary non-copyable captures to the worker. Channels, atomics, mutexes and task groups remain shareable. Joining a worker waits for completion. It does not transfer a moved value back to the caller.

In this example the last read of `shared` precedes the exclusive borrow for `append`. The worker then takes ownership of `xs`. The parallel loop uses only the atomic counter.

```iris
def append(xs: &mut list<i64>) -> i64 { push(xs, 3); return len(xs) }
def main() -> i64 {
    val group = task_group()
    val count = atomic(0)
    val xs = list(1, 2)
    val shared = &xs
    assert(len(shared) == 2)
    assert(append(&mut xs) == 3)
    spawn(group) {
        push(xs, 4)
        atomic_add(count, len(xs))
    }
    par for i in 0..64 { atomic_add(count, 1) }
    task_group_join(group)
    assert(atomic_load(count) == 68)
    return 0
}
```

For `par for`, the compiler checks writes through named helpers and closures that mutate captured storage. Direct tensor writes can use a separate element or row per iteration. For example, `out[i] = out[i] * k` uses the same iteration index for both accesses. The check requires a consistent number of indices and the loop variable in the first dimension for every access to that output. A constant destination or an access such as `out[7 - i]` can overlap another iteration. An explicit shared parameter remains read-only.

Use synchronized handles when multiple workers need to modify the same state. These checks have limits around indirect dispatch, foreign calls and unsafe code.

The native collector coordinates entry with the publication of parallel work. Requests for cycle collection and zero-reference sweeps during active parallel work can return without collecting. A subsequent request can collect once the runtime is idle. Normal reference counting continues while workers run.

---

## 4. Zero-Cost Stack Promotion & `+0` Borrow Elision

`GcAnnotatePass` and `llvm_ir` apply two static ownership optimizations:
- **Interprocedural `+0` borrowed parameters**: Non-escaping read-only parameters (and `&T` helpers) elide entry `Retain` and exit `Release`.
- **Stack `MakeStruct` promotion**: Non-escaping scalar-only `MakeStruct` allocations whose references only flow into field loads or `+0` borrowed calls promote directly to entry-block `alloca` slots, bypassing `@iris_alloc_bytes` and `@iris_register_native_drop`.

---

## 5. Checking native allocations

`gc_stats()` exposes counters including `raw_bytes_live`, `raw_bytes_peak`, `rc_live` and `tasks_live`. These track runtime-managed allocations. External libraries and allocator overhead can consume additional process memory.

- Set `IRIS_LEAK_CHECK=1` to run cleanup at normal process exit. After tape cleanup, cycle collection and tensor-cache shutdown, the runtime reports any remaining live bytes, counted objects or tasks to stderr with the prefix `iris leak check:`. This report precedes the final forced cleanup. It does not change the program's exit status.
- Set `IRIS_MEM_REPORT=1` for a second measurement after cleanup. Check both the exit status and stderr. A zero post-cleanup count alone can hide a leak during execution.
- A fatal runtime error exits immediately. Exit-time cleanup and reports do not run on that path.
- Frame pools bulk-free scratch allocations. Detach any data that must outlive the frame before resetting its pool.

## 6. Storage and ownership rules

A tensor owns its live buffer. `tensor_pool_init(limit_bytes)` enables reuse of idle buffers with the same byte size. A positive limit caps cached payload bytes, zero allows an uncapped cache, and a negative limit returns `-1`. Reinitializing an enabled pool leaves its settings unchanged. Destroying the pool releases idle buffers. Live tensors remain usable and keep their buffers until release. Both kinds of buffers count toward `raw_bytes_live`.

The differentiable tensor constructor checks the dimensions and element count before allocating a tensor buffer. Invalid shapes report `E0404`. The Python adapter uses a fallible entry point so invalid input can become a Python exception.

Bounded channels allocate a small queue and grow it as messages arrive, up to their configured capacity. The limit counts messages. It does not reserve the maximum amount of memory up front.

Atomic loads acquire an owned snapshot before unlocking. Native callers of `iris_atomic_load` must drop the returned box or transfer its ownership. IRIS code handles this automatically. The compiler rejects a store with a different payload type, arithmetic on nonnumeric cells and non-mutex handles passed to `mutex_unlock`. Code must still pair each successful lock with an unlock.

Weak handles to lists and maps observe shared storage in both backends. Upgrading a live handle produces a strong reference. Once the last owner is gone, an upgrade returns `none`. Keep a strong handle in use through the last observation that needs it. The compiler may release a local at its last use. Scalar and string values use snapshots. The interpreter releases shared containers through reference counting. Its `gc_collect()` returns success without running the native cycle collector.

A `par for` loop holds its captures until its workers finish. The compiler releases the temporary environment on return, including for empty ranges. For tasks launched with `spawn`, receiving a message only guarantees that the sender reached the send. Use `spawn(group)` and `task_group_join(group)` when cleanup must finish before the caller continues. The [socket test](../tests/test_async_sockets.iris) shows how to receive the replies before joining.

A completed task owns its result until the last task handle is released. Repeated awaits can read the result. Cancelling a pending task removes its entry from the current thread's ready queue or timer list. `timeout_after` leaves the input task running. Keep its handle and await it later or explicitly cancel it. A leak check performed while work is still pending can report live tasks.

## 7. Running the checks

```powershell
cargo test --locked -p iris --test ownership_lifetimes --test memory_leaks --test runtime_errors
./scripts/check_runtime_memory.ps1
```

The runtime check needs Windows x64, Clang with AddressSanitizer and the MSVC toolchain. It compiles a standalone runtime fixture. It checks balanced allocations, a deliberate leak in a separate process, and rejected allocation and list sizes. The concurrent test overlaps weak upgrades, final releases, weak-handle destruction and atomic updates. It runs once with objects allocated before the runtime enters multithreaded mode and once with objects allocated afterwards. The fixture also requests collection during task submission and from workers allocating and releasing lists. Logs are under `target/runtime-memory`. AddressSanitizer checks memory access errors and does not detect every data race.

On Linux, run `bash scripts/check_runtime_tsan.sh` with GCC and ThreadSanitizer available. A deliberately racy control must trigger the expected sanitizer report before the runtime fixture runs. The fixture must finish with balanced allocation counts, no retained bytes, no live reference-counted objects and no race report. This checks the exercised thread schedules only.

On Linux and macOS the compiler also supports `IRIS_SANITIZE=address`. Set `IRIS_SANITIZE_LEAKS=1` to enable leak detection on supported sanitizer builds.

