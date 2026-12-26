"""End-to-end demonstration of IRIS Workload A (signal kernels) + Workload B (PID control)."""

from __future__ import annotations

from array import array
import math
from pathlib import Path
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from iris_bridge import AdaptiveController, IrisAbi, SignalEngine  # noqa: E402


def run_signal_workload(engine: SignalEngine) -> None:
    """Run Workload A on a 10,000-sample synthetic noisy sine wave."""
    n = 10_000
    samples = array(
        "d",
        (math.sin(0.02 * i) + 0.35 * math.sin(0.45 * i) for i in range(n)),
    )

    t0 = time.perf_counter()
    scaled = engine.scale_bias(samples, gain=2.0, offset=1.5)
    filtered = engine.fir8(scaled)
    rms_val = engine.rms(filtered)
    dot_val = engine.dot(samples, filtered)
    iris_ms = (time.perf_counter() - t0) * 1000.0

    # Pure-Python reference check for scale_bias
    t1 = time.perf_counter()
    py_scaled = [x * 2.0 + 1.5 for x in samples]
    py_ms = (time.perf_counter() - t1) * 1000.0

    max_err = max(abs(a - b) for a, b in zip(scaled, py_scaled))
    assert max_err < 1e-12, f"scale_bias mismatch: {max_err}"
    print("=== Workload A: Signal Processing (IRIS HKT + SignalWindow<f64, 8>) ===")
    print(f"Shared library : {engine.abi.path}")
    print(f"Samples        : {n}")
    print(f"Scaled max err : {max_err:.3e}")
    print(f"FIR8 RMS       : {rms_val:.6f}")
    print(f"Dot(in, fir8)  : {dot_val:.4f}")
    print(f"Timings        : IRIS pipeline={iris_ms:.2f} ms (py scale_bias ref={py_ms:.2f} ms)")


def run_control_workload(abi: IrisAbi) -> None:
    """Run Workload B simulating a closed-loop thermal/position plant over 80 ticks."""
    plant_pos = 0.0
    plant_vel = 0.0
    setpoint = 50.0
    dt = 0.05

    print("\n=== Workload B: Closed-Loop Adaptive PID Controller ===")
    with AdaptiveController(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=abi) as ctrl:
        last = None
        for tick in range(80):
            last = ctrl.step(setpoint=setpoint, measured=plant_pos, dt=dt)
            accel = last.output - 1.4 * plant_vel - 0.15 * plant_pos
            plant_vel += accel * dt
            plant_pos += plant_vel * dt
            if tick in (0, 1, 9, 29, 79):
                print(
                    f"tick={tick:2d} step={last.step_count:2d} pos={plant_pos:7.3f} "
                    f"cmd={last.output:7.3f} err={last.error:7.3f} clamped={last.clamped}"
                )
        assert last is not None and last.step_count == 80
        assert abs(last.error) < 5.0, f"controller failed to converge: err={last.error}"


def main() -> None:
    abi = IrisAbi()
    engine = SignalEngine(abi=abi)
    run_signal_workload(engine)
    run_control_workload(abi)


if __name__ == "__main__":
    main()
