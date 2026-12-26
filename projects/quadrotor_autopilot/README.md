# Quadrotor autopilot

A planar quadrotor flies a survey mission from noisy sensors. The autopilot only
sees a Kalman-filtered estimate of the vehicle's state. A separate safety monitor
checks the true state against a geofence, a battery reserve and a tilt limit. The
flight console is a desktop app built with `std.ui_studio`.

The model is planar: horizontal position, altitude and pitch, with two rotors.
It is not a 6-DOF simulation, and the program has never flown real hardware.

## Files

| File | What it holds |
|---|---|
| `vehicle.iris` | `Vec2` and `Thrust` copy records with operator impls, rigid-body dynamics, ground contact, and the `WindModel` trait (calm, steady breeze, gust front) used through `dyn WindModel` |
| `estimator.iris` | Seeded sensor noise, GPS every fifth step, barometer, a gyro with bias, and one linear Kalman filter per axis plus a complementary pitch filter that learns the gyro bias |
| `autopilot.iris` | `plan_mission`, which returns `result<Mission, MissionError>`; cascaded position, altitude and attitude control; the `Phase` and `AbortCause` choices; and the safety monitor |
| `selftest.iris` | Asserted end-to-end checks, deterministic, run on both backends |
| `view.iris` | Application state, the `std.ui_studio` view, the flight canvas, and event handling |
| `main.iris` | The window's frame loop, command-line flags, and the `test_` functions |

How the types are used:
- A rejected mission is a `MissionError` value. It is either `Empty`, `OutsideFence(i)`, `BelowGround(i)` or `LegTooLong(i, metres)`, and `describe_mission_error` turns it into text.
- The flight phase is a payload choice (`Leg(i)`, `Hold(i, seconds)`, `Aborted(AbortCause)`).
- Read-only methods take `self: &Flight`, so they do not consume the flight record.

## Run it

From this directory:

```bash
iris run selftest.iris                 # asserted checks
iris test main.iris                    # console tests (native)
iris run main.iris                     # open the flight console
iris run main.iris -- --headless-snapshot shot.png --frames 160 --page flight
```

`--page` is `flight`, `estimator` or `log`, and `--light` selects the daylight theme.
`--frames N` runs N simulation frames (two 40 ms steps each, by default) before the
snapshot is taken.

The console has:
- Run/Pause, Step, Reset, New noise and an operator Abort button.
- A choice of wind model, and sliders and steppers for wind strength and simulation speed.
- A collapsible mission tree.
- A side-view canvas showing the geofence, waypoints, the flown trail, the estimate, the rotors and thrust.
- Altitude, error and pitch charts, filter-state bars, and a paged flight log.
- Toasts when the flight lands or aborts.

## What has been checked (2026-12-22, Windows, debug build)

- **`selftest.iris` passes natively and on the interpreter (`IRIS_FORCE_INTERP=1`), with the same output.**
  - In calm air the mission lands after 27 s. The position estimate's RMS error is 24 cm.
  - In gusts (base 1.0 m/s, gust 2.5 m/s, period 5 s) it lands after 30 s, with an RMS error of 26 cm.
  - The four invalid plans are rejected with the expected error.
  - A 30 m/s steady wind pushes the vehicle through a geofence moved in to 18 m. The monitor aborts, and the vehicle lands.
  - Limit: weaker winds (9, 15 and 20 m/s) did not reach the fence, so the abort test depends on that extreme case.
- **The four console tests pass natively (`iris test main.iris`) and on the interpreter.** The interpreter run called them from a temporary `main`, since `iris test` runs natively only. The tests cover:
  - page layout;
  - every control, driven by simulated pointer events;
  - an operator abort that lands;
  - three painted frames on the headless host.
- **Snapshots.** Headless snapshots of the flight page, taken after 160 frames, are byte-identical from the native build and the interpreter. The estimator and log pages were rendered natively only.

Limits:
- The filter is linear per axis, not an extended Kalman filter, and its noise model is simulated.
- The wind models are simple.
- The snapshot renderer is the CPU `tiny-skia` rasterizer.
