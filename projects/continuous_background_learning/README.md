# Background Learning Rig

A motor swinging a payload arm, a controller that relies on a model of it,
a thread that keeps learning that model while the arm runs, and a gate that
decides when a learned model may replace the one in use. The console is
built with `std.ui_studio`.

Every 0.01 s:
1. The controller computes the torque that its model says will make the arm follow the reference (computed torque with PD feedback, saturated at 30 N m).
2. The simulated plant moves; the rate sensor adds noise.
3. The measured step is added to the current batch.

Every 0.25 s (a batch of 25 steps):
1. The rig reads the learner thread's answer to the previous batch: its latest estimate of inertia, friction and load torque.
2. The gate reviews that estimate on the current batch, which the learner has not seen. It swaps the estimate in only if:
   - the learner has seen at least 200 samples;
   - the inertia is positive and the friction not negative;
   - it predicts the batch's next rates at least 20% better (RMS) than the model in use.
3. The batch goes to the learner thread over a channel, and the arm carries on while it learns.

The learner is recursive least squares with forgetting (factor 0.995) on the
plant's one-step equation, which is linear in three numbers from which
inertia, friction and load follow (see the top of `learner.iris`). The plant is
a single rigid axis with viscous friction and a constant load; it is a model
built to exercise the learner and the gate, not a motor simulation.

## Files

| File | What it holds |
|---|---|
| `plant.iris` | The true hardware (`Plant`, a `copy record`), `plant_step`, the `Change` choice (`Payload`, `Friction`, `Load`), the `Motion` choice (`Sweep`, `Pause`), the six scenarios, a seeded `Rng`, and `fixed` for number formatting |
| `learner.iris` | The controller's `Model` (a separate type from `Plant`), recursive least squares (`Rls`), the learner thread (`learn`, fed `Job.Learn(batch)` or `Job.Stop` over a `chan<Job>`, answering on a `chan<Candidate>`), the `Link` the rig holds, and the gate: `review` returns `result<Model, Refusal>`, with `Refusal` one of `TooFewSamples(n)`, `NotPhysical(j, b)` or `NotBetter(new, old)` |
| `rig.iris` | The reference, the controller, and the `Rig` record that steps everything and keeps the history, the gate's `Verdict`s and the log |
| `selftest.iris` | Asserted checks of the plant, the learner, each refusal, the learner thread, and whole runs |
| `compare.iris` | Every scenario in three modes, asserted (see below) |
| `view.iris` | Application state (`App`, with a `Page` choice), the `std.ui_studio` view, the arm canvas and parameter plots, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- The controller and the learner only ever see a `Model`. `Plant` is a different type, so the truth can't leak into them by accident; only the simulation step and the view's "True hardware" readout read it.
- Every gate decision is a `result<Model, Refusal>`, so the code that applies it must handle each refusal. The rig counts them by kind; the Gate page lists the reason for each.
- The learner thread is a plain function over two typed channels. `rig_stop` sends `Job.Stop` and waits for the thread's last answer, and the app calls it on reset and on exit, so a run leaves no thread behind (`IRIS_LEAK_CHECK=1` would report one).

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris run compare.iris                  # 6 scenarios x 3 modes, asserted
iris test main.iris                    # app tests (native)
iris run main.iris                     # open the console
iris run main.iris -- --headless-snapshot shot.png --scenario 4 --seconds 30 --page learning
```

The command-line flags are:
- `--scenario` is 0 to 5, in the order of the sidebar.
- `--seconds` runs that long before the snapshot, up to 40.
- `--no-learning` and `--no-gate` start with those switched off.
- `--page` is `tracking`, `learning` or `gate`.
- `--light` selects the daylight theme.

The console has:
- Run/Pause, 0.25 s, 5 s and Reset buttons; **Background learning** and **Gate** toggles, both switchable mid-run; and a stepper for batches per frame.
- In the sidebar: the six scenarios; the true hardware, the model in use and the learner's latest estimate; the learner's sample count and uncertainty; and a log of hardware changes and swaps.
- A **Tracking** page: stat cards, a canvas of the arm with its reference and the motor torque, the tracking error over time, the last gate decision, and run progress.
- A **Learning** page: inertia, friction and load torque over time, each with the true value, the learner's estimate and the model in use; and the learner's uncertainty (log10 of its covariance trace).
- A **Gate** page: refusals by reason and a paged table of every decision, newest first.

## What has been checked (2026-12-23, Windows, debug build)

- **`compare.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter, with identical output.** Each scenario runs 40 s in each mode. The error is the worst RMS tracking error over a 0.25 s batch, in milliradians, from 30 s to 40 s ("Arm held still": from 25 s to 30 s, just after the arm starts moving again).

  | Scenario | Learning, gate | Learning, no gate | No learning |
  |---|---|---|---|
  | Payload swap at 8 s | 1.41 (9 swaps) | 1.30 | 21.76 |
  | Friction x3 at 8 s | 1.89 (11) | 1.30 | 15.22 |
  | Load torque reversed at 8 s | 1.48 (13) | 1.30 | 13.87 |
  | Payload at 8 s, friction x0.4 at 20 s | 1.68 (11) | 1.31 | 21.01 |
  | **Arm held still, 10 s to 25 s** | **14.37 (0)** | **37.26** | 14.37 |
  | No change | 1.37 (0) | 1.30 | 1.37 |

  Without the gate all 159 candidates are swapped in, the first after 0.5 s.

  What this shows, and its limits:
  - **When the hardware changes, learning recovers and the old model does not:** 1.4 to 1.9 mrad against 14 to 22.
  - **The gate costs some accuracy.** In every scenario where the arm keeps moving, swapping in every candidate tracks better (1.30 mrad) than the gate, which keeps an older model in use until a new one is 20% better.
  - **The gate earns its place only in "Arm held still".** While the arm stands still, the measurements say almost nothing about inertia; the estimated inertia drifts from 0.994 to 0.401, and the learner's uncertainty (its covariance trace) grows from 0.019 to 14, about 750 times. None of these drifted models predicts the still arm 20% better than the model in use, so the gate refuses all of them, and the restart is exactly as good as with no learning. Without the gate the drifted model is in use when the arm starts again, and the restart error is 2.6 times as large.
  - **The 20% threshold is what protects.** With the threshold at 5% instead (a deliberate mutation, not shipped), three drifted models got in during the pause and the restart error was 39.20 mrad, worse than without a gate.
  - **The same threshold leaves models out of date.** Once both models predict about as well as the sensor noise allows, neither can be 20% better. On the Gate page of a 30 s two-change run, the last twelve decisions have held-out errors of 2.4 to 3.8 mrad/s for both models. In that scenario the friction in use stays at 0.708 N m s from the last swap, at 23.25 s, to the end, while the true value is 0.512 and the learner's estimate at 30 s is 0.521. The feedback covers it, at 1.68 mrad.
  - **The "Not physical" refusal never fired** in any of these runs; it is checked only by `selftest.iris` with a hand-made candidate.
- **`selftest.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter, with identical output.** It checks:
  - one plant step, each kind of change, and the paused reference against hand-worked values;
  - identification from 300 noise-free samples within 1% of the true parameters (friction comes out 1.2855 against 1.28: the starting guess is not fully outweighed after 300 samples);
  - each refusal kind, and the generation number of a swapped-in model;
  - that the learner thread computes exactly what learning in line computes, batch by batch;
  - whole runs: after the payload swap, the first swap between 8 s and 9 s and inertia in use within 0.1 of 2.5; no swaps with no change; and the held-still comparison above.
- **The four app tests pass natively (`iris test main.iris`, with `IRIS_LEAK_CHECK=1`) and on the interpreter.** `iris test` runs natively only, so the interpreter run called them from a temporary `main`. They cover the layout of all three pages; every control, driven by simulated pointer events; whole runs from the toolbar of the payload and held-still scenarios with the gate on and off; and painted frames on the headless host.
- **Mutants.** Weakening the gate's "better" test, ignoring the gate switch, or shortening the 5 s button each makes a check fail, on both backends where the check is in `selftest.iris`.
- **Snapshots.** Headless snapshots of the Tracking and Learning pages ("Arm held still", 30 s) are byte-identical from the native build and the interpreter. The interactive window was not opened in this check; the headless host draws the same frames.

Not checked: the desktop window under real input, any display scaling but 100%, any platform but Windows, and any real motor: the plant and its sensor noise are simulated.
