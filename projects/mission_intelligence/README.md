# Mission Intelligence

A simulated lunar orbiter with a safety governor, and a mission console built
with `std.ui_studio`.

Each simulated minute runs the same loop:
1. The sensors report the spacecraft's state, with noise and any injected fault.
2. A monitor judges whether each telemetry channel can be trusted.
3. A planner proposes the action worth the most science.
4. A governor predicts the next minute from telemetry. It refuses the proposal if the proposal would cross a limit, or if it needs a channel the monitor no longer trusts. A refused proposal is replaced by the first safe fallback.

The spacecraft model is deterministic and small: one battery, one bus
temperature, one reaction wheel, a two-hour circular orbit with a fixed
eclipse and ground-station pass, and five targets. It is a model built to
exercise the governor, not a flight-dynamics simulation; its constants are in
`spacecraft.iris`.

## Files

| File | What it holds |
|---|---|
| `spacecraft.iris` | The true state (`Craft`), the `Limits`, the `Action` and `Fault` payload choices, orbit geometry, and `advance`, which steps power, heat, wheel momentum and science data by one minute |
| `monitor.iris` | Sensors with seeded noise (`Rng`, a `copy record` with methods), the `Health` choice (`Nominal`, `Drift(f64)`, `Stuck`, `Invalid`), and `watch`. `watch` flags out-of-range readings, repeated readings and, with a one-sided CUSUM, solar output or wheel momentum that departs from the model. It also estimates the true solar factor and wheel disturbance |
| `planner.iris` | `propose`: the most valuable action from telemetry alone, with no knowledge of the limits |
| `governor.iris` | `review` returns `result<Action, Veto>`; `decide` records a `Decision` with the veto as `option<Veto>`; `fallback` tries desaturate, then charge, then idle |
| `mission.iris` | The `Mission` record and `mission_step`. The step checks the **true** state against the limits after every minute, whether or not the governor is on, and records any breach as a `Breach` choice. Also the five scenarios |
| `selftest.iris` | Asserted checks of geometry, physics, the monitor, the governor and four orbits of every scenario |
| `soak.iris` | A longer asserted run (see below) |
| `view.iris` | Application state (`App`, with a `Page` choice), the `std.ui_studio` view, the orbit canvas, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- Each outcome is a choice with a payload, so every `when` must handle all of them:
  - a refusal is a `Veto`, carrying the predicted value or the untrusted channel;
  - a channel's state is a `Health`;
  - a limit crossed is a `Breach`.
- The governor sees only `Reading`, never `Craft`: `review` and `decide` take `&Reading` and `&Monitor`, so they can't read the true state.
- Functions that only read take `&T`; the mission state is passed by value and returned.

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris run soak.iris                     # 560 eight-orbit missions, asserted
iris test main.iris                    # app tests (native)
iris run main.iris                     # open the console
iris run main.iris -- --headless-snapshot shot.png --scenario 1 --steps 260
```

The command-line flags are:
- `--scenario` is 0 to 4, in the order of the sidebar.
- `--steps` simulates that many minutes before the snapshot, up to 960.
- `--no-governor` starts with the governor off.
- `--page` is `orbit`, `telemetry` or `decisions`.
- `--light` selects the daylight theme.

The console has:
- Run/Pause, Minute, Orbit and Reset buttons, a **Safety governor** toggle (switchable mid-flight), and a stepper for minutes simulated per frame.
- In the sidebar:
  - the five scenarios;
  - each telemetry channel as the governor sees it, with its health badge;
  - the faults and when they start;
  - the monitor's estimates;
  - the limits.
- An **Orbit** page:
  - stat cards of the true state against each limit;
  - a canvas of the orbit, drawn from above the pole: the sun, the moon's shadow, the ground-station arc, the targets, and the spacecraft with its instrument boresight, which turns red inside the sun limit;
  - the last decision;
  - mission progress.
- A **Telemetry** page: charts of battery, bus temperature and wheel momentum over the last four orbits, and refusals by reason.
- A **Decisions** page: a paged table of every decision, newest first, with the refusal reason, and a table of limit breaches.

## What has been checked (2026-12-22, Windows, debug build)

- **`selftest.iris` passes natively (with `IRIS_LEAK_CHECK=1`) and on the interpreter (`IRIS_FORCE_INTERP=1`), with byte-identical output.** It checks:
  - orbit geometry against hand-worked values;
  - one minute of physics for charging, observing into a nearly full buffer, and downlinking with and without the station;
  - the monitor's detection: an out-of-range reading, a stuck sensor on its third repeat, and a degraded array noticed within three minutes of the fault;
  - each veto kind and the fallback order;
  - four orbits of each of the five scenarios with no limit crossed;
  - a first breach on the first orbit without the governor: the planner points the instrument 33 degrees from the sun at minute 79.
- **`soak.iris` passes natively with `IRIS_LEAK_CHECK=1`, in about 8 s.** It runs 280 missions:
  - seven fault sets: none, each of the four faults alone, the array and wheel faults together, and the two sensor faults together;
  - each with four fault start times and ten noise seeds;
  - each for eight orbits;

  and repeats them all without the governor, so 560 missions in total. Results:

  | Fault set | Runs crossing a limit, with the governor |
  |---|---|
  | None, any single fault, or both sensor faults | 0 of 240 |
  | **Degraded array and wheel friction together** | **40 of 40** |
  | Any set, without the governor | 280 of 280 |

  **Limit: the governor fails when the two power-and-momentum faults come together.** In those 40 runs:
  - 36 crossed the wheel limit first and 4 the battery limit;
  - the first breach came between minutes 314 and 448.

  The governor looks one minute ahead. It lets the planner spend energy on science until the battery and the wheel both need it, and then no action it allows keeps both limits.

  A rough budget from the model's constants says the spacecraft itself is not the problem. With 2.5 times the disturbance, the wheel needs about 16 desaturations an orbit, at least 8 of them in sunlight, and the array gives 55 percent. A schedule that gives up science then loses about 1.4 Wh, under 1 percent of the battery, an orbit. That figure is arithmetic, not a run. The soak asserts this failure, so a better governor will fail the soak until this section is updated.
- **The four app tests pass natively (`iris test main.iris`, with `IRIS_LEAK_CHECK=1`) and on the interpreter.** `iris test` runs natively only, so the interpreter run called them from a temporary `main`. The tests cover:
  - layout of all three pages, with and without decisions logged;
  - every control, driven by simulated pointer events;
  - eight orbits of the degraded-array scenario run frame by frame:
    - with the governor: no breach, a completion toast, and history trimmed to four orbits;
    - without it: breaches and an error toast naming the first one;
  - painted frames on the headless host.

  A deliberately wrong assert fails on both backends.
- **Snapshots.** A headless snapshot of the degraded-array scenario at minute 260 is byte-identical from the native build and the interpreter. The Telemetry and Decisions pages were rendered natively only. The interactive window was not opened in this check; the headless host draws the same frames.

Not checked: the desktop window under real input, any display scaling but 100%, and any platform but Windows.
