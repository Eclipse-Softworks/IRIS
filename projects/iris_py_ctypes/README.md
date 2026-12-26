# IRIS + Python `ctypes` Integration (`iris_py_ctypes`)

Native C-ABI shared library compiled directly from IRIS with `iris build --shared` and consumed from Python via `ctypes`, pairing IRIS compile-time type safety with ergonomic Python signal-processing and control workflows.

## Architecture

- **IRIS Core ([`iris_core/lib.iris`](iris_core/lib.iris))**:
  - **Higher-Kinded Pipeline Envelopes**: `StageEnvelope[S, F[_], T]` over unary constructors `SingleBox[T]`, `ListBox[T]`, and `OptionBox[T]`, with `copy record` stage witnesses (`RawStage` → `FilteredStage` → `ClampedStage`) and generic `hkt_passthrough[F[_], T]`.
  - **Const-Generic Fixed Window**: `SignalWindow[T, const N: usize]` (`FIR_TAPS: usize = 8`, validated via `const def validate_fir_taps`) for bounded zero-allocation 8-tap FIR smoothing.
  - **Bounded Generic Metrics**: `trait SignalMetric` with `metric_energy[T where T: SignalMetric]`.
  - **Algebraic Control Outcomes & Strict Ownership**: `choice ActuationResult { Linear(f64, f64), Clamped(f64, f64) }` checked under `--strict-ownership --strict-effects`.
  - **Workloads Exported at C ABI**:
    - **Workload A (Signal Kernels)**: `iris_signal_scale_bias`, `iris_signal_dot`, `iris_signal_rms`, `iris_signal_fir8`, `iris_checked_div`.
    - **Workload B (Stateful PID Controller)**: `iris_ctrl_create`, `iris_ctrl_set_bounds`, `iris_ctrl_step`, `iris_ctrl_last_error`, `iris_ctrl_last_clamped`, `iris_ctrl_step_count`, `iris_ctrl_reset`, `iris_ctrl_destroy`.
- **C-ABI Error & Ownership Bridge (`iris build --shared`)**:
  - Thread-local `IrisErrorTrap` captures runtime traps such as `E0402` (division by zero) and exposes them via `iris_shared_last_error()` without aborting the Python process.
  - `iris_shared_list_from_f64` / `iris_shared_list_to_f64` / `iris_shared_release_list` manage `IrisList*` transfers cleanly.
- **Python Package ([`python/iris_bridge`](python/iris_bridge))**:
  - [`loader.py`](python/iris_bridge/loader.py): discovers prebuilt artifacts or auto-invokes `iris --strict-ownership --simd build --shared`.
  - [`abi.py`](python/iris_bridge/abi.py): explicit `argtypes`/`restype`, ABI version validation, `array('d')` and optional NumPy `float64` `ndarray` marshaling, deterministic `try/finally` list cleanup, and `IrisRuntimeError` conversion.
  - [`engine.py`](python/iris_bridge/engine.py): `SignalEngine` and context-managed `AdaptiveController` (`weakref.finalize` fallback + explicit `.close()`).

## Build & Run

```powershell
# 1. Check, format, and leak-test IRIS core
iris --strict-ownership --strict-effects check projects/iris_py_ctypes/iris_core/lib.iris
iris fmt --check projects/iris_py_ctypes/iris_core/lib.iris
$env:IRIS_LEAK_CHECK = "1"; iris --strict-ownership test projects/iris_py_ctypes/iris_core/lib.iris

# 2. Build native C-ABI shared library (`.dll` / `.so` / `.dylib`)
iris --strict-ownership --simd build --shared -o projects/iris_py_ctypes/dist/iris_py_ctypes.dll projects/iris_py_ctypes/iris_core/lib.iris

# 3. Run Python unit + 5,000-iteration soak tests, demo, and benchmark
python -m unittest discover -s projects/iris_py_ctypes/python/tests -v
python projects/iris_py_ctypes/python/examples/demo_all.py
python projects/iris_py_ctypes/python/examples/benchmark.py
```

## Minimal Python Usage

```python
from iris_bridge import AdaptiveController, SignalEngine

engine = SignalEngine()
smoothed = engine.fir8(engine.scale_bias([1.0, 2.0, 3.0, 4.0], gain=2.0, offset=0.5))

with AdaptiveController(kp=2.0, ki=0.5, kd=0.1, out_limit=10.0, slew_rate=50.0) as ctrl:
    tick = ctrl.step(setpoint=12.0, measured=0.0, dt=0.05)
    print(tick.output, tick.error, tick.clamped, tick.step_count)
```

## What a call costs

Crossing from Python into IRIS costs more than the arithmetic of one tick or one number, so send whole jobs.

**Loops.** `step()` per tick is for measurements that arrive one at a time. When the ticks are known, use one call:

```python
from iris_bridge import AdaptiveController, LinearPlant

with AdaptiveController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0) as ctrl:
    run = ctrl.run(LinearPlant.first_order(decay=0.5, dt=0.05), setpoint=50.0, dt=0.05, ticks=100_000)
    print(run.positions[-1], run.commands[-1])     # one array('d') entry per tick
```

`run` simulates the plant too: `LinearPlant` has up to two linear states (`integrator`, `first_order`, `mass_damper`, or its own coefficients). For recorded measurements use `step_batch`. A plant written in Python, or a real one, still needs `step()` per tick.

**Numbers.** Pass an `array('d')` (or a contiguous `float64` NumPy array): it is read in place, and an array comes back. A list is converted number by number both ways.

Medians from `python/examples/benchmark.py` (Windows 11, Python 3.15, 23 December 2026):

| Work | Pure Python | IRIS |
|---|---|---|
| PID loop, 100,000 ticks | 32.6 ms | `step()` per tick 114.5 ms; `run()` 1.8 ms |
| PID loop, 10,000 ticks | 3.2 ms | `step()` per tick 11.6 ms; `run()` 0.11 ms |
| `scale_bias`, 100,000 numbers | 3.2 ms | list 3.5 ms; array 0.34 ms; array with `out=` 0.02 ms |
| `scale_bias`, 10,000 numbers | 0.26 ms | list 0.28 ms; array 0.006 ms; array with `out=` 0.003 ms |

So `step()` per tick stays about 3.5 times slower than Python, and a plain list gains nothing on work this small.
