"""Apples-to-apples benchmark: Pure Python vs NumPy vs Zero-Copy IRIS (ctypes)."""

from __future__ import annotations

from array import array
import math
from pathlib import Path
import statistics
import sys
import time
from typing import Callable, Optional

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from iris_bridge import AdaptiveController, IrisAbi, LinearPlant, SignalEngine  # noqa: E402

try:
    import numpy as np  # type: ignore[import-not-found]
except ImportError:
    np = None  # type: ignore[assignment]

FIR8_WEIGHTS = (0.04, 0.08, 0.14, 0.24, 0.24, 0.14, 0.08, 0.04)


# ---------------------------------------------------------------------------
# Pure Python references matching IRIS semantics
# ---------------------------------------------------------------------------

def py_scale_bias(xs: list[float], gain: float, offset: float) -> list[float]:
    return [x * gain + offset for x in xs]


def py_fir8(xs: list[float]) -> list[float]:
    n = len(xs)
    if n == 0:
        return []
    first = xs[0]
    ring = [first] * 8
    w = FIR8_WEIGHTS
    out = [0.0] * n
    for i in range(n):
        head = i & 7
        ring[head] = xs[i]
        acc = 0.0
        for k in range(8):
            acc += w[k] * ring[(head - k) & 7]
        out[i] = acc
    return out


def py_dot(xs: list[float], ys: list[float]) -> float:
    acc = 0.0
    for a, b in zip(xs, ys):
        acc += a * b
    return acc


def py_rms(xs: list[float]) -> float:
    n = len(xs)
    if n == 0:
        return 0.0
    inv_n = 1.0 / n
    acc = 0.0
    for x in xs:
        acc += x * x * inv_n
    return math.sqrt(acc)


class PyPidController:
    """Exact pure-Python equivalent of `iris_ctrl_step_buf`."""

    __slots__ = (
        "kp",
        "ki",
        "kd",
        "out_min",
        "out_max",
        "slew_rate",
        "integral",
        "prev_error",
        "prev_output",
        "last_error",
        "last_clamped",
        "step_count",
    )

    def __init__(
        self,
        *,
        kp: float,
        ki: float,
        kd: float,
        out_limit: float,
        slew_rate: float,
    ) -> None:
        lim = abs(out_limit)
        self.kp = kp
        self.ki = ki
        self.kd = kd
        self.out_min = -lim
        self.out_max = lim
        self.slew_rate = abs(slew_rate)
        self.integral = 0.0
        self.prev_error = 0.0
        self.prev_output = 0.0
        self.last_error = 0.0
        self.last_clamped = False
        self.step_count = 0

    def step(self, setpoint: float, measured: float, dt: float) -> float:
        err = setpoint - measured
        d_err = (err - self.prev_error) / dt if self.step_count > 0 else 0.0
        cand_integral = self.integral + err * dt
        cmd = self.kp * err + self.ki * cand_integral + self.kd * d_err
        clamped = False
        if self.slew_rate > 0.0 and self.step_count > 0:
            max_delta = self.slew_rate * dt
            hi = self.prev_output + max_delta
            lo = self.prev_output - max_delta
            if cmd > hi:
                cmd = hi
                clamped = True
            elif cmd < lo:
                cmd = lo
                clamped = True
        if cmd > self.out_max:
            cmd = self.out_max
            clamped = True
        elif cmd < self.out_min:
            cmd = self.out_min
            clamped = True
        if not clamped:
            self.integral = cand_integral
        self.prev_error = err
        self.prev_output = cmd
        self.last_error = err
        self.last_clamped = clamped
        self.step_count += 1
        return cmd


def py_pid_loop(ticks: int) -> float:
    """The closed loop the PID benchmark times, from a fresh controller."""
    ctrl = PyPidController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0)
    meas = 0.0
    for _ in range(ticks):
        meas += ctrl.step(50.0, meas, 0.05) * 0.01
    return meas


# ---------------------------------------------------------------------------
# NumPy references
# ---------------------------------------------------------------------------

def np_scale_bias(arr, gain: float, offset: float):
    return arr * gain + offset


def np_fir8(arr, weights):
    n = len(arr)
    if n == 0:
        return arr.copy()
    padded = np.empty(n + 7, dtype=np.float64)
    padded[:7] = arr[0]
    padded[7:] = arr
    return np.convolve(padded, weights, mode="valid")


def np_dot(x_arr, y_arr) -> float:
    return float(np.dot(x_arr, y_arr))


def np_rms(arr) -> float:
    if len(arr) == 0:
        return 0.0
    return float(np.sqrt(np.mean(arr * arr)))


# ---------------------------------------------------------------------------
# Timing helper & accuracy checks
# ---------------------------------------------------------------------------

def bench(fn: Callable[[], object], *, warmups: int = 3, runs: int = 11) -> tuple[float, float]:
    """Run `fn` and return `(median_ms, min_ms)`."""
    for _ in range(warmups):
        fn()
    samples_ms: list[float] = []
    for _ in range(runs):
        t0 = time.perf_counter()
        fn()
        samples_ms.append((time.perf_counter() - t0) * 1000.0)
    return statistics.median(samples_ms), min(samples_ms)


def verify_accuracy(engine: SignalEngine, abi: IrisAbi) -> None:
    n = 128
    xs_list = [math.sin(0.07 * i) + 0.3 * math.cos(0.41 * i) for i in range(n)]
    ys_list = [math.cos(0.05 * i) - 0.2 * math.sin(0.29 * i) for i in range(n)]

    py_sb = py_scale_bias(xs_list, 2.25, -0.75)
    ir_sb = engine.scale_bias(xs_list, 2.25, -0.75)
    assert max(abs(a - b) for a, b in zip(py_sb, ir_sb)) < 1e-12

    py_f = py_fir8(xs_list)
    ir_f = engine.fir8(xs_list)
    assert max(abs(a - b) for a, b in zip(py_f, ir_f)) < 1e-12

    assert abs(py_dot(xs_list, ys_list) - engine.dot(xs_list, ys_list)) < 1e-10
    assert abs(py_rms(xs_list) - engine.rms(xs_list)) < 1e-12

    if np is not None:
        w = np.array(FIR8_WEIGHTS, dtype=np.float64)
        xs_np = np.array(xs_list, dtype=np.float64)
        ys_np = np.array(ys_list, dtype=np.float64)
        assert np.max(np.abs(np_scale_bias(xs_np, 2.25, -0.75) - engine.scale_bias(xs_np, 2.25, -0.75))) < 1e-12
        assert np.max(np.abs(np_fir8(xs_np, w) - engine.fir8(xs_np))) < 1e-12
        assert abs(np_dot(xs_np, ys_np) - engine.dot(xs_np, ys_np)) < 1e-10
        assert abs(np_rms(xs_np) - engine.rms(xs_np)) < 1e-12

    # PID controller parity check across 50 closed-loop steps + sim_plant
    py_pid = PyPidController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0)
    with (
        AdaptiveController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=abi) as ir_pid,
        AdaptiveController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=abi) as ir_sim,
    ):
        meas = 0.0
        for _ in range(50):
            u_py = py_pid.step(50.0, meas, 0.05)
            u_ir = ir_pid.step(50.0, meas, 0.05).output
            assert abs(u_py - u_ir) < 1e-12
            meas += u_ir * 0.01
        sim_meas = ir_sim.sim_plant(50.0, 0.05, 50)
        assert abs(meas - sim_meas) < 1e-12


def _fmt_ms(ms: float) -> str:
    return f"{ms:8.4f} ms"


def _fmt_ratio(other_ms: float, iris_ms: float) -> str:
    if iris_ms <= 0.0:
        return "   inf x"
    return f"{other_ms / iris_ms:6.2f}x"


def run_signal_benchmarks(engine: SignalEngine, abi: IrisAbi) -> None:
    print("=== Workload A: Zero-Copy IRIS vs NumPy vs Pure Python (median ms) ===")
    sizes = (1_000, 10_000, 100_000, 1_000_000)
    w_np = np.array(FIR8_WEIGHTS, dtype=np.float64) if np is not None else None
    scale_c = abi.lib.iris_buf_scale_bias
    fir8_c = abi.lib.iris_buf_fir8
    dot_c = abi.lib.iris_buf_dot
    rms_c = abi.lib.iris_buf_rms

    for n in sizes:
        runs = 5 if n >= 100_000 else 15
        warmups = 2 if n >= 100_000 else 4
        if np is not None:
            idx = np.arange(n, dtype=np.float64)
            xs_np = np.sin(0.02 * idx) + 0.35 * np.cos(0.31 * idx)
            ys_np = np.cos(0.03 * idx) - 0.25 * np.sin(0.19 * idx)
            out_np = np.empty(n, dtype=np.float64)
            x_ptr = int(xs_np.ctypes.data)
            y_ptr = int(ys_np.ctypes.data)
            o_ptr = int(out_np.ctypes.data)
        else:
            xs_arr = array("d", (math.sin(0.02 * i) + 0.35 * math.cos(0.31 * i) for i in range(n)))
            ys_arr = array("d", (math.cos(0.03 * i) - 0.25 * math.sin(0.19 * i) for i in range(n)))
            out_arr = array("d", [0.0] * n)
            xs_np = xs_arr
            ys_np = ys_arr
            x_ptr = xs_arr.buffer_info()[0]
            y_ptr = ys_arr.buffer_info()[0]
            o_ptr = out_arr.buffer_info()[0]

        run_py = n <= 100_000
        xs_list = xs_np.tolist() if run_py else []
        ys_list = ys_np.tolist() if run_py else []

        cases: list[
            tuple[
                str,
                Optional[Callable[[], object]],
                Optional[Callable[[], object]],
                Callable[[], object],
                Callable[[], object],
            ]
        ] = [
            (
                "scale_bias",
                (lambda: py_scale_bias(xs_list, 2.0, 1.5)) if run_py else None,
                (lambda: np_scale_bias(xs_np, 2.0, 1.5)) if np is not None else None,
                lambda: engine.scale_bias(xs_np, 2.0, 1.5),
                lambda: scale_c(x_ptr, o_ptr, n, 2.0, 1.5),
            ),
            (
                "fir8",
                (lambda: py_fir8(xs_list)) if run_py else None,
                (lambda: np_fir8(xs_np, w_np)) if np is not None else None,
                lambda: engine.fir8(xs_np),
                lambda: fir8_c(x_ptr, o_ptr, n),
            ),
            (
                "dot",
                (lambda: py_dot(xs_list, ys_list)) if run_py else None,
                (lambda: np_dot(xs_np, ys_np)) if np is not None else None,
                lambda: engine.dot(xs_np, ys_np),
                lambda: dot_c(x_ptr, y_ptr, n),
            ),
            (
                "rms",
                (lambda: py_rms(xs_list)) if run_py else None,
                (lambda: np_rms(xs_np)) if np is not None else None,
                lambda: engine.rms(xs_np),
                lambda: rms_c(x_ptr, n),
            ),
        ]

        print(f"\n[N = {n:,}]")
        print(
            f"{'Kernel':<11} | {'Pure Py':>11} | {'NumPy':>11} | "
            f"{'IRIS e2e':>11} ({'vs NP':>7}) | {'IRIS kern':>11} ({'vs NP':>7})"
        )
        print("-" * 82)

        for name, py_fn, np_fn, e2e_fn, kern_fn in cases:
            py_str = _fmt_ms(bench(py_fn, warmups=1, runs=min(runs, 5))[0]) if py_fn is not None else "    skipped"
            np_med = bench(np_fn, warmups=warmups, runs=runs)[0] if np_fn is not None else None
            e2e_med = bench(e2e_fn, warmups=warmups, runs=runs)[0]
            kern_med = bench(kern_fn, warmups=warmups, runs=runs)[0]

            np_str = _fmt_ms(np_med) if np_med is not None else "        N/A"
            vs_np_e2e = _fmt_ratio(np_med, e2e_med) if np_med is not None else "    N/A"
            vs_np_kern = _fmt_ratio(np_med, kern_med) if np_med is not None else "    N/A"
            print(
                f"{name:<11} | {py_str} | {np_str} | "
                f"{_fmt_ms(e2e_med)} ({vs_np_e2e}) | {_fmt_ms(kern_med)} ({vs_np_kern})"
            )


def run_marshalling_benchmarks(engine: SignalEngine) -> None:
    """What the numbers are passed in decides the cost: a list is converted both ways."""
    print("\n=== Passing numbers: scale_bias from a list or an array('d') (median ms) ===")
    print(f"{'Numbers':>8} | {'Pure Py':>11} | {'list -> list':>12} | {'array -> array':>14} | {'array, out=':>11}")
    print("-" * 70)
    for n in (10_000, 100_000):
        xs = [math.sin(0.02 * i) for i in range(n)]
        arr = array("d", xs)
        out = array("d", arr)
        cases = (
            lambda: py_scale_bias(xs, 2.0, 1.5),
            lambda: engine.scale_bias(xs, 2.0, 1.5),
            lambda: engine.scale_bias(arr, 2.0, 1.5),
            lambda: engine.scale_bias(arr, 2.0, 1.5, out=out),
        )
        py, lists, arrays, reused = (bench(fn)[0] for fn in cases)
        print(f"{n:>8,} | {_fmt_ms(py)} | {_fmt_ms(lists):>12} | {_fmt_ms(arrays):>14} | {_fmt_ms(reused)}")


def run_pid_benchmarks(abi: IrisAbi) -> None:
    print("\n=== Workload B: PID loop, one call per tick or one call in all (median ms) ===")
    print(
        f"{'Ticks':>8} | {'Pure Py':>11} | {'step() per tick':>15} | {'bare call':>11} | "
        f"{'run(), 1 call':>13} ({'vs Py':>7})"
    )
    print("-" * 82)

    for ticks in (10_000, 100_000):
        py_ctrl = PyPidController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0)
        with AdaptiveController(
            kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=abi
        ) as ir_ctrl:
            ptr = ir_ctrl._require_ptr()
            step_c = ir_ctrl._step_buf_fn

            def run_py() -> float:
                meas = 0.0
                for _ in range(ticks):
                    u = py_ctrl.step(50.0, meas, 0.05)
                    meas += u * 0.01
                return meas

            def run_ir_raw() -> float:
                meas = 0.0
                for _ in range(ticks):
                    u = step_c(ptr, 50.0, meas, 0.05)
                    meas += u * 0.01
                return meas

            def run_ir_step() -> float:
                meas = 0.0
                for _ in range(ticks):
                    meas += ir_ctrl.step(50.0, meas, 0.05).output * 0.01
                return meas

            def run_ir_whole() -> float:
                ir_ctrl.reset()
                return ir_ctrl.run(LinearPlant.integrator(0.01), 50.0, 0.05, ticks).positions[-1]

            assert abs(py_pid_loop(ticks) - run_ir_whole()) < 1e-9
            py_med, _ = bench(run_py, warmups=1, runs=5)
            step_med, _ = bench(run_ir_step, warmups=1, runs=5)
            raw_med, _ = bench(run_ir_raw, warmups=1, runs=5)
            whole_med, _ = bench(run_ir_whole, warmups=3, runs=11)

            print(
                f"{ticks:>8,} | {_fmt_ms(py_med)} | {_fmt_ms(step_med):>15} | {_fmt_ms(raw_med)} | "
                f"{_fmt_ms(whole_med):>13} ({_fmt_ratio(py_med, whole_med)})"
            )


def main() -> None:
    abi = IrisAbi()
    engine = SignalEngine(abi=abi)
    print(f"Python {sys.version.split()[0]} | NumPy {np.__version__ if np is not None else 'not installed'}")
    print(f"IRIS shared library: {abi.path}")
    verify_accuracy(engine, abi)
    run_signal_benchmarks(engine, abi)
    run_marshalling_benchmarks(engine)
    run_pid_benchmarks(abi)


if __name__ == "__main__":
    main()
