# IRIS Adaptive Systems Lab

Open `target/adaptive_systems_lab/IRIS-Evolution/IRIS-Lab.exe` on Windows. To share the application, extract the entire `target/adaptive_systems_lab/IRIS-Lab.zip` archive and keep the DLLs, licences and evidence files beside the executable. The native package runs offline with its own compiler and LLVM runtime. It needs no separate Python or IRIS installation.

## Run a fresh search

Select **Self-evolution** and **Run search**, or launch `IRIS-Lab.exe --evolve`. Each trial starts a new simulated cart with the original controller. The native worker searches expressions over position error and velocity using 25 training examples. It generates two IRIS programs from the winning expression, one raw and one with an output limit derived from the motor rating. Both face the seven promotion checks on 12 separate inputs. A policy can be rejected before taking control or rolled back after activation.

For a comparison, toggle **Noise** and run again with the same seed. This perturbs training labels by at most 0.15 N. **Seed +** changes the random sequence. The validation examples remain fixed. The same validation set is reused across runs, so it is unsuitable as an independent final benchmark after tuning on the displayed results.

**Copy results folder path** copies the location of the last run. Each run saves its own folder under `%LOCALAPPDATA%\IRIS\Lab` containing the two generated sources, training and validation data, decisions, audit log and checkpoint. Checkpoints live beside their logs. The app verifies the chain at capture, without an external trust anchor. No trial replaces the application, changes the compiler, or carries a promoted policy into the next trial.

## One-minute walkthrough

1. In **Cart control**, press **Play**. The blue line shows where the simulated cart would go with the original controller. Use **Hide baseline** to isolate the updated trajectory.
2. At 4 seconds IRIS rejects an update that allocates memory. Select **Automatic rollback** to jump to 8 seconds. The next candidate passed seven checks but requested more than the 10 N motor limit. The previous controller supplies the force for that step.
3. Resume playback. At 12 seconds the third controller takes over. Watch the difference between the two paths after the next change of direction.
4. Switch to **Sensor fusion** and select **Jump to next spike**. Compare the rejected measurement, fused estimate and simulated ground truth.
5. Open **Replay evidence** for the original cart and sensor runs. Their records are in `audit.jsonl`, `audit.head.json` and `report.txt` beside the executable.

Select a graph to jump to a time or drag the playback slider. Cycle through 1x, 2x and 4x with the speed button. Space toggles playback, the arrow keys step one second or change evidence pages, Home and End jump to the limits, and Tab switches experiments. Start directly in the sensor view with `IRIS-Lab.exe --sensors`.

## Rebuild and verify

Use Python 3 and Cargo on Windows. Put `LLVM-C.dll` on PATH or set `IRIS_LLVM_C_API` to the file. From the repository root run

```powershell
cargo build --release --bin iris
cargo build --release -p iris_ui_host
python projects/adaptive_systems_lab/run.py --open
```

Omit `--open` to package without launching a window. The builder uses the release compiler, then debug, then PATH. It requires `iris_ui_host.dll` beside that compiler. It builds the [native search adapter](engine.rs) with Cargo and the UI with strict ownership and effect checks. Headless checks exercise the app from an isolated directory, examine runtime leak diagnostics and verify the generated source hashes against the decision logs. Screenshots are under `target/adaptive_systems_lab`.

## What runs when

[run.py](run.py) runs the [cart experiment](../evolving_cart_controller/README.md) and [sensor simulation](../lifecycle_sensor_fusion/simulate.iris) at build time. IRIS verifies the audit chain during capture. The package includes a readable summary and the captured files. The viewer does not authenticate those files again at launch.

[main.iris](main.iris) uses the native IRIS UI host for drawing and input. At startup [simulation.iris](simulation.iris) computes the traces locally using the original cart model, fixed controller equations and seeded sensor filter. Playback reconstructs the captured schedule. The build checks segment errors, peak forces, schedule, rejected command, sensor RMS errors and rejection counts against the source runs. [trace.iris](trace.iris) checks the same samples on the native and interpreted backends.

The **Cart control** replay uses three candidates supplied in advance. It is captured without fresh trials (`--trials 0`), to show how the force limit undoes a swap in service; with them the second candidate is refused before it drives. **Self-evolution** generates its own pair at runtime through the [shared engine](../../src/evolution/live.rs). All timelines use simulated time. These experiments establish no physical hardware or deadline guarantees.
