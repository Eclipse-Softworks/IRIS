# Memory Management in IRIS

IRIS guarantees deterministic memory reclamation without garbage-collection pauses or mandatory arena frame pools. Native code manages heap memory through three coordinated layers:

1. **Unified 16-Byte Aligned Allocator & Inline Headers** (`src/runtime/iris_runtime.c`, `src/runtime/iris_runtime.h`)
2. **Uniform `+1` SSA Reference Counting & Cycle Collection** (`src/pass/gc_annotate.rs`, `src/codegen/llvm_ir.rs`, `src/codegen/llvm_orc.rs`)
3. **Deterministic RAII `Drop` Elaboration & Affine Ownership (`--strict-ownership`)** (`src/lower/`, `src/pass/cfg_borrow_checker.rs`, `src/pass/drop_elaboration.rs`)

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
- **Callee `+1` convention**: IRIS functions retain their heap parameters on entry (exempting `__poll_*` param 0, which borrows the executor's task pointer) and transfer `+1` owned return values to callers. Callers take direct ownership of `+1` results from module calls, `CallClosure`, `DynCall`, `ListPop`, `ChanRecv`, `map_entries`, and async task constructors without double-retaining.
- **Exact intra-block last-use & critical-edge `Release`**:
  - Non-escaping values are released immediately after their last instruction use within a block (after any post-instruction `Retain`s on extracted children or struct/trait-object stores).
  - Mutable local `CellNew` / `CellStore` slots and module `state` globals use retain-before-release swaps and release on function return.
  - Temporary `IrisVal*` boxes created by `MapSet`/`MapGet`/`MapContains`/`MapRemove` (plus zero-box `iris_map_*_str` string-key fast paths), `ListContains`, `Print`, `json_stringify`, `map_entries`, `ListPop` (`iris_unbox_pop_ptr`), and `ChanRecv` are freed immediately after use.
  - Conditional/switch branches insert trampoline `Release`/`Retain` edge blocks when a value dies along one arm only.
- **Bacon–Rajan cycle collection**: uses a dynamically grown `possible_roots` buffer (no fixed overflow cap) and traverses `IrisList`, `IrisMap`, `IrisOption`, `IrisResult`, `IrisClosure`, `IrisEnum` (`IRIS_TAG_ENUM`), `IrisMutex`, `IrisTraitObject`, and native records.

---

## 3. Deterministic RAII `Drop` & `--strict-ownership`

Types implementing `trait Drop` run deterministic destructors at:
- Lexical `{ ... }` block exit (`exit_drop_scope_with_drops`)
- Variable reassignment (`var r = ...; r = next` drops old `r` before overwriting)
- Loop iteration boundaries and early `break` / `continue` exits (`emit_drops_since`)
- Explicit `return`, `?` propagation, and tail-expression returns

When a value is statically `Moved` across all paths before exit, `CfgBorrowCheckerPass` prunes the `IrInstr::Drop`. When moved conditionally along one CFG branch (`MoveStatus::MaybeMoved`), `CfgBorrowCheckerPass` synthesizes a stack boolean drop-flag (`CellNew`/`CellStore`/`CellLoad`/`CondBr`) so `Drop::drop` runs if and only if ownership was not transferred.

Pass `--strict-ownership` (or set `IRIS_STRICT_OWNERSHIP=1`) to enforce affine move-by-default semantics on all non-`Copy` types while keeping `Copy` types (`i64`, `f64`, `bool`, unit `()`, tag-only `choice` enums, immutable slices, `copy record` value records, and `Copy` tuples/arrays) implicitly copyable. Pass `IRIS_STRICT_RECORD_OWNERSHIP=1` for record-only strict mode.

Under `--strict-ownership`:
- **Opt-in bitwise `Copy`**: Plain data records without heap-managed fields or `Drop` destructors can be declared `copy record Point { x: f64, y: f64 }`. Declaring `copy record` on a type with non-`Copy` fields or a `Drop` impl is rejected at compile time with `E0204`.
- **Shared & mutable borrows (`&T`, `&mut T`)**: Functions and methods (`&self`, `param: &Type`, `&mut Type`) borrow values without moving ownership (`+0` read-only reference). Moving out of a shared `&T` binding or parameter is rejected with `E0507`.
- **Explicit deep copy (`.clone()`)**: Non-`Copy` values (`str`, `list<T>`, `map<K, V>`, `option<T>`, `result<T, E>`, payload `choice` enums, tuples/arrays, and non-`Drop` records) expose `.clone()` via shared borrow (without moving the receiver). Records with `impl Drop` require an explicit user `clone` method (`E0277` otherwise).
- **Diagnostics & stdlib isolation**: Move/use-after-move diagnostics (`E0382`) suggest `&var` borrows, `var.clone()`, or `copy record`. Standard library modules (`<stdlib>/*`) remain insulated from breaking existing callers while exporting `copy record` value types and RAII guards (`OwnedUiHost`, `OwnedDrawBuffer`).

---

## 4. Zero-Cost Stack Promotion & `+0` Borrow Elision

`GcAnnotatePass` and `llvm_ir` apply two static ownership optimizations:
- **Interprocedural `+0` borrowed parameters**: Non-escaping read-only parameters (and `&T` helpers) elide entry `Retain` and exit `Release`.
- **Stack `MakeStruct` promotion**: Non-escaping scalar-only `MakeStruct` allocations whose references only flow into field loads or `+0` borrowed calls promote directly to entry-block `alloca` slots, bypassing `@iris_alloc_bytes` and `@iris_register_native_drop`.

---

## 5. Leak Detection & Frame Pools

- **`gc_stats()`** returns live runtime counters: `raw_bytes_live`, `raw_bytes_peak`, `rc_live`, `tasks_live`, `weak_refs_invalidated`, `cycles_collected`, etc.
- **`IRIS_LEAK_CHECK=1`** enables full runtime teardown at process exit and reports any remaining live allocations, RC entries, live tasks, and top allocation sites (`exit(0)` on zero leaks, exit `1` on leaks).
- **`IRIS_SANITIZE_LEAKS=1`** enables LSan leak detection when running binaries compiled with `-fsanitize=address`.
- **`ui_frame_pool_*`**: Remains available as an optional scratch-arena optimization for UI workloads, though no longer required to avoid memory leaks.
