# Superoptimizer lab

A superoptimizer for small straight-line integer programs, with a desktop app
built with `std.ui_studio`. You pick a kernel such as `x * 9` and a word width
(4, 6 or 8 bits). The lab then does three things:
- applies six peephole rules;
- searches every expression of up to two operations for a cheaper equivalent;
- accepts a candidate only once it gives the same result as the kernel **on every input of that width**.

Nothing is compiled to machine code. Despite the directory name, there is no JIT:
programs are run by an evaluator written in IRIS. "Cost" comes from a fixed
latency model (multiply 3 cycles, every other operation 1, inputs and constants
free), not from measurements on a processor.

## Files

| File | What it holds |
|---|---|
| `ir.iris` | The instruction set. `Kind` (10 operations), the `Op` payload choice (`Arg`, `Imm`, `Un(Kind, i64)`, `Bin(Kind, i64, i64)`) and `Program`. Also semantics masked to any width from 1 to 32 bits, the latency model, printing, and validation: `check_program` returns `result<Program, ProgramError>` |
| `rewrite.iris` | The `Rule` choice and the peephole optimizer: constant folding, algebraic identities, strength reduction, shift merging, common subexpressions and dead code. `optimize` runs them in rounds and records each application |
| `search.iris` | Equivalence checking. `prove_equal` runs every input and returns a `Proof`; `test_equal` is a seeded random test returning `result<i64, Counterexample>`. Also the kernel library, and the enumerative search with its candidate encoding |
| `selftest.iris` | Asserted checks, deterministic, run on both backends |
| `view.iris` | Application state, the `std.ui_studio` view, the dataflow canvas, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- An instruction is a payload choice, so every `when` over an `Op` handles all four shapes. The operation inside it is a second choice, `Kind`.
- A program with a forward operand, a missing input, no instructions or an unsupported width becomes a `ProgramError` value, and `describe_program_error` turns it into text.
- A proof is a `Proof` choice with three outcomes:
  - `Equal(n)`: all n inputs agree.
  - `Differs(Counterexample)`: the input that tells the two programs apart.
  - `TooLarge(bits)`: nothing was run.

  Only `Equal` counts, so an input space too big to check can't pass as proved.
- Functions that only read a program take `&Program`.

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris test main.iris                    # app tests (native)
iris run main.iris                     # open the lab
iris run main.iris -- --headless-snapshot shot.png --kernel 2 --search
```

The command-line flags are:
- `--kernel` is 0 to 7, in the order of the sidebar.
- `--width` is 0, 1 or 2, for 4, 6 or 8 bits.
- `--search` runs the search to the end.
- `--verify` runs the 32-bit random test.
- `--page` is `program`, `search` or `rewrites`.
- `--light` selects the daylight theme.

The app has:
- Search, Step, Restart and "Test 32-bit" buttons, and a segmented control that picks the word width.
- In the sidebar: the eight kernels with their costs, a stepper for operations per candidate (1 or 2), a slider for candidates examined per frame, and chips that switch constants in and out of the search's pool.
- A **Program** page. It shows stat cards, plus a canvas with the original, the peephole result and the search result as dataflow graphs.
- A **Search** page. It shows progress, counts of candidates evaluated, skipped, matched and proved, a chart of the cheapest proved cost, and a paged table of near misses with the input that disproves each one.
- A **Rewrites** page. It shows both instruction listings, the rule applications round by round, and the six rules with an example of each.

## What has been checked (2026-12-22, Windows, debug build)

- **`selftest.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter (`IRIS_FORCE_INTERP=1`), with byte-identical output.** It checks:
  - **Semantics:** wrap-around, masking and out-of-range shifts at 4, 6 and 8 bits, and the printed form of a program.
  - **Validation:** four invalid programs are each rejected with the expected message.
  - **Peephole rules:** every kernel's peephole result has the expected cost and is proved equal to the kernel on all 4-bit inputs. Common-subexpression elimination, shift merging and constant folding are each checked on their own.
  - **Width:** `(x * 4) & 255` becomes `x << 2`. That is proved on all 256 8-bit inputs and disproved on 9-bit words at x = 64. The 32-bit random test also finds a difference.
  - **Enumeration:** the candidate index round-trips through `encode`/`decode`, and `(x << 3) + x` decodes from its index and is proved equal to `x * 9`.
  - **Search:**
    - It finds `x << 2`, `x + -1`, `x` and `x ^ y` for four kernels, each proved on all 4-bit inputs.
    - With one operation allowed, it examines every candidate for `x * 9` and finds nothing cheaper.
- **The four app tests pass natively (`iris test main.iris`) and on the interpreter.** The interpreter run called them from a temporary `main`, since `iris test` runs natively only. The tests cover:
  - layout of all three pages;
  - every control, driven by simulated pointer events;
  - a search run frame by frame to a proved result;
  - painted frames on the headless host.
- **Snapshots.** A headless snapshot of "Clear lowest bit" after a full 8-bit search is byte-identical from the native build and the interpreter. The other pages were rendered natively only. The interactive window was not opened in this check; the headless host draws the same frames.

Limits:
- **Proofs** check every input, so they are complete, but only up to 2^20 inputs: one input up to 20 bits, or two inputs up to 10 bits each. Past that, `prove_equal` returns `TooLarge` without running anything; the selftest checks this at 21 and 32 bits. The app proves at 4, 6 or 8 bits.
- **The 32-bit button** runs 4,000 random inputs. It is a test, not a proof, and it can miss a difference.
- **The search** covers expressions of at most two operations over the inputs and a pool of constants (1, 2, 3, 4, 8 and -1 by default), in a fixed shape. It cannot find a form that needs three operations or a constant outside the pool. With one input and all six constants there are 46,697 candidates; it stops early once nothing left can be cheaper.
- **Correctness is width-specific.** A result proved at 8 bits is only claimed for 8 bits, as the `(x * 4) & 255` kernel shows.
- **Programs are straight-line** integer code: there are no branches, loads or stores, and no division.
- **Found while building it:** a peephole rule could redirect the program's result to an earlier instruction and drop the rest. The exhaustive proof caught it, because "Xor cancels" became `-1`. `apply_rule` now truncates correctly, and the selftest proves every kernel's peephole result.
