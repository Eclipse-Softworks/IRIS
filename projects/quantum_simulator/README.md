# Quantum circuit lab

A state-vector simulator for circuits of up to 8 qubits, with a desktop app built
with `std.ui_studio`. You choose an algorithm and step through its gates, watching
the amplitudes, per-qubit probabilities and entanglement change as you go. You can
then sample measurements and compare the counts with the predicted probabilities.

It simulates an ideal machine: there is no noise model, and nothing here runs on
quantum hardware. The state vector holds 2^n complex amplitudes, so the 8-qubit
limit is a design choice, not a performance result.

## Files

| File | What it holds |
|---|---|
| `complex.iris` | `Complex` and `Mat2` copy records, `impl Add/Sub/Mul` for `Complex`, and the single-qubit gate matrices (H, X, Y, Z, phase, Ry, Rz) |
| `register.iris` | The `Register` record and the `Gate` choice (`H(q)`, `Cnot(c, t)`, `Ccz(a, b, c)` and 9 others). Also gate application, probabilities, single-qubit purity, a seeded `Rng`, sampling, and measurement with collapse |
| `circuit.iris` | `Circuit`, the `CircuitError` choice and `check_circuit`, which returns `result<Circuit, CircuitError>`. Also the `Algorithm` trait, implemented by `BellPair`, `Ghz`, `Grover` and `Interference`, and `algorithm_library`, which returns them as a `list<dyn Algorithm>` |
| `selftest.iris` | Asserted checks, deterministic, run on both backends |
| `view.iris` | Application state, the `std.ui_studio` view, the circuit diagram, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- A gate is a payload choice, so `when` over a `Gate` must handle every kind. A new gate kind will not compile until every match handles it.
- A circuit is checked once, by `check_circuit`, before it runs. A bad circuit becomes a `CircuitError` value (`NoQubits`, `TooManyQubits(n)`, `QubitOutOfRange(gate, q)` or `RepeatedQubit(gate, q)`), and `describe_circuit_error` turns it into text.
- Functions that only read a register or circuit take `&Register` or `&Circuit`.
- Basis labels put q0 rightmost: in `|011>`, q0 and q1 are 1.

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris test main.iris                    # app tests (native)
iris run main.iris                     # open the circuit lab
iris run main.iris -- --headless-snapshot shot.png --algorithm 2 --gates 20
```

`--algorithm` is 0 (Bell), 1 (GHZ), 2 (Grover) or 3 (Interference); `--gates N`
applies the first N gates; `--measure` samples the final state; `--page` is
`circuit`, `state` or `shots`; `--light` selects the daylight theme.

The app has:
- Play/Pause, Step, Run all, Reset and Measure buttons, and a segmented control that picks the algorithm.
- Steppers for the GHZ size (2 to 6 qubits) and the Grover marked state (0 to 7), a shots slider, and a phase toggle.
- A collapsible, paged gate tree.
- A circuit diagram. It shows which gates have been applied and each qubit's P(1). When there are up to 4 qubits, it also draws a phase wheel per amplitude.
- A paged state-vector table, probability charts, and a counts chart. A table compares each outcome's measured frequency with its probability.

## What has been checked (2026-12-22, Windows, debug build)

- **`selftest.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter (`IRIS_FORCE_INTERP=1`), with the same output.** It checks:
  - **Gate algebra:** H·H = I, S·S = Z, and two π/4 phase gates make a π/2 phase gate.
  - **Validation:** four invalid circuits are each rejected with the expected message.
  - **Algorithm results:**
    - Bell gives 0.5 on |00> and |11>, with single-qubit purity 0.5.
    - GHZ on 4 qubits gives 0.5 on |0000> and |1111>.
    - Interference gives |1> with certainty.
    - Two Grover rounds on 3 qubits find the marked state with probability 121/128 = 0.9453125, for each of the 8 possible marked states. One round on 2 qubits finds it with certainty.
  - **Norm:** a 60-gate pseudo-random 4-qubit circuit keeps total probability within 1e-12 of 1.
  - **Measurement:** 2000 Bell samples give only |00> and |11>, with |00> between 900 and 1100 times (999 in the recorded run). Measuring a qubit collapses it.
- **The four app tests pass natively (`iris test main.iris`) and on the interpreter.** The interpreter run called them from a temporary `main`, since `iris test` runs natively only. The tests cover:
  - layout of all three pages;
  - the controls, driven by simulated pointer events (algorithm choice, steppers, slider, toggle, play);
  - playing a circuit to the end;
  - painted frames on the headless host.
- **Snapshots.** A headless snapshot of Grover after 20 gates is byte-identical from the native build and the interpreter. The other pages were rendered natively only.

Limits:
- There is no noise or decoherence model.
- Gates are limited to the 12 kinds in `Gate`. There are no arbitrary unitaries or mid-circuit classical control.
- Sampling uses a seeded pseudo-random generator, so the same state always gives the same counts.
- The snapshot renderer is the CPU `tiny-skia` rasterizer.
