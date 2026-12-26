"""High-level Pythonic signal processing and cyber-physical control APIs."""

from __future__ import annotations

from array import array
from dataclasses import dataclass
from numbers import Real
from pathlib import Path
from typing import Any, Iterable, NamedTuple, Optional, Union

from .abi import IrisAbi, _NP, as_f64_buffer, as_mut_f64_buffer


def _alloc_zero_array_d(n: int) -> tuple[array[float], int]:
    """Allocate an `n`-element `array('d')` and return `(buf, ptr_int)`."""
    buf = array("d")
    if n > 0:
        buf.frombytes(b"\x00" * (8 * n))
        return buf, buf.buffer_info()[0]
    return buf, 0


def _as_given(result: array, samples: object):
    """An `array('d')` for an `array('d')`, a list for any other sequence.

    A list has to be built one Python float at a time.
    """
    given = isinstance(samples, array) and samples.typecode == "d"
    return result if given else result.tolist()


class SignalEngine:
    """Workload A wrapper executing zero-copy IRIS HKT + const-generic SIMD kernels."""

    def __init__(
        self,
        abi: Optional[IrisAbi] = None,
        *,
        lib_path: Optional[Path | str] = None,
        auto_build: bool = True,
    ) -> None:
        self.abi = abi if abi is not None else IrisAbi(lib_path=lib_path, auto_build=auto_build)
        lib = self.abi.lib
        self._abi_ver_fn = lib.iris_signal_abi_version
        self._buf_scale_bias = lib.iris_buf_scale_bias
        self._buf_fir8 = lib.iris_buf_fir8
        self._buf_dot = lib.iris_buf_dot
        self._buf_rms = lib.iris_buf_rms
        self._checked_div = lib.iris_checked_div
        self._check_err = self.abi.check_error

    def abi_version(self) -> int:
        ver = int(self._abi_ver_fn())
        self._check_err()
        return ver

    def scale_bias(
        self,
        samples: Iterable[float],
        gain: float,
        offset: float,
        *,
        out: Optional[Any] = None,
    ):
        """Compute `out[i] = samples[i] * gain + offset` over zero-copy contiguous buffers."""
        src_owner, src_ptr, n, is_np = as_f64_buffer(samples)
        if out is not None:
            dst_owner, dst_ptr, _ = as_mut_f64_buffer(out, n)
            if n > 0:
                ret = self._buf_scale_bias(src_ptr, dst_ptr, n, float(gain), float(offset))
                if ret != n:
                    self._check_err()
            _ = src_owner
            return dst_owner

        if is_np and _NP is not None:
            dst = _NP.empty(n, dtype=_NP.float64)
            if n > 0:
                ret = self._buf_scale_bias(src_ptr, int(dst.ctypes.data), n, float(gain), float(offset))
                if ret != n:
                    self._check_err()
            _ = src_owner
            return dst

        if n == 0:
            return _as_given(array("d"), samples)
        dst_buf, dst_ptr = _alloc_zero_array_d(n)
        ret = self._buf_scale_bias(src_ptr, dst_ptr, n, float(gain), float(offset))
        if ret != n:
            self._check_err()
        _ = src_owner
        return _as_given(dst_buf, samples)

    def fir8(self, samples: Iterable[float], *, out: Optional[Any] = None):
        """Apply IRIS's 8-tap causal FIR filter (`SignalWindow<f64, 8>`) over zero-copy buffers."""
        src_owner, src_ptr, n, is_np = as_f64_buffer(samples)
        if out is not None:
            dst_owner, dst_ptr, _ = as_mut_f64_buffer(out, n)
            if n > 0:
                ret = self._buf_fir8(src_ptr, dst_ptr, n)
                if ret != n:
                    self._check_err()
            _ = src_owner
            return dst_owner

        if is_np and _NP is not None:
            dst = _NP.empty(n, dtype=_NP.float64)
            if n > 0:
                ret = self._buf_fir8(src_ptr, int(dst.ctypes.data), n)
                if ret != n:
                    self._check_err()
            _ = src_owner
            return dst

        if n == 0:
            return _as_given(array("d"), samples)
        dst_buf, dst_ptr = _alloc_zero_array_d(n)
        ret = self._buf_fir8(src_ptr, dst_ptr, n)
        if ret != n:
            self._check_err()
        _ = src_owner
        return _as_given(dst_buf, samples)

    def dot(self, xs: Iterable[float], ys: Iterable[float]) -> float:
        """Compute inner product `<xs, ys>`; raises `IrisRuntimeError` on length mismatch."""
        x_owner, x_ptr, nx, _ = as_f64_buffer(xs)
        y_owner, y_ptr, ny, _ = as_f64_buffer(ys)
        if nx != ny:
            self._checked_div(1, 0)
            self._check_err()
        if nx == 0:
            return 0.0
        res = float(self._buf_dot(x_ptr, y_ptr, nx))
        if res == 0.0:
            self._check_err()
        _ = (x_owner, y_owner)
        return res

    def rms(self, samples: Iterable[float]) -> float:
        """Compute root-mean-square magnitude via IRIS's bounded `SignalMetric` trait."""
        x_owner, x_ptr, n, _ = as_f64_buffer(samples)
        if n == 0:
            return 0.0
        res = float(self._buf_rms(x_ptr, n))
        if res == 0.0:
            self._check_err()
        _ = x_owner
        return res

    def checked_div(self, a: int, b: int) -> int:
        """Checked integer division demonstrating `E0402` -> `IrisRuntimeError` bridging."""
        res = int(self._checked_div(int(a), int(b)))
        if res == 0:
            self._check_err()
        return res


class ControlStepResult(NamedTuple):
    """Telemetry returned by a single `AdaptiveController.step(...)` tick."""

    output: float
    error: float
    clamped: bool
    step_count: int


@dataclass
class LinearPlant:
    """What a controller drives, for `AdaptiveController.run`: up to two states.

    Each tick, `pos' = a11*pos + a12*vel + b1*cmd` and
    `vel' = a21*pos + a22*vel + b2*cmd`. `pos` and `vel` hold the state after
    a run, so a second run carries on from there.
    """

    pos: float = 0.0
    vel: float = 0.0
    a11: float = 1.0
    a12: float = 0.0
    a21: float = 0.0
    a22: float = 0.0
    b1: float = 0.0
    b2: float = 0.0

    @classmethod
    def integrator(cls, gain: float, *, pos: float = 0.0) -> "LinearPlant":
        """`pos += gain * cmd` each tick."""
        return cls(pos=pos, b1=gain)

    @classmethod
    def first_order(cls, decay: float, dt: float, *, pos: float = 0.0) -> "LinearPlant":
        """`pos += (cmd - decay * pos) * dt` each tick: a tank, a heater."""
        return cls(pos=pos, a11=1.0 - decay * dt, b1=dt)

    @classmethod
    def mass_damper(
        cls, damping: float, stiffness: float, dt: float, *, pos: float = 0.0, vel: float = 0.0
    ) -> "LinearPlant":
        """`vel += (cmd - damping*vel - stiffness*pos) * dt`, then `pos += vel * dt`."""
        keep = 1.0 - damping * dt
        return cls(
            pos=pos,
            vel=vel,
            a11=1.0 - stiffness * dt * dt,
            a12=keep * dt,
            a21=-stiffness * dt,
            a22=keep,
            b1=dt * dt,
            b2=dt,
        )


class ControlRun(NamedTuple):
    """One entry per tick: the command given, and the position after it."""

    commands: array
    positions: array


class AdaptiveController:
    """Workload B RAII wrapper over an unboxed 13-slot IRIS PID state slice."""

    def __init__(
        self,
        *,
        kp: float,
        ki: float = 0.0,
        kd: float = 0.0,
        out_limit: float = 100.0,
        slew_rate: float = 0.0,
        abi: Optional[IrisAbi] = None,
        lib_path: Optional[Path | str] = None,
        auto_build: bool = True,
    ) -> None:
        self.abi = abi if abi is not None else IrisAbi(lib_path=lib_path, auto_build=auto_build)
        lim = abs(float(out_limit))
        self._state = array(
            "d",
            [
                float(kp),
                float(ki),
                float(kd),
                -lim,
                lim,
                abs(float(slew_rate)),
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.0,
                0.05,
            ],
        )
        self._state_ptr = self._state.buffer_info()[0]
        self._closed = False
        lib = self.abi.lib
        self._step_buf_fn = lib.iris_ctrl_step_buf
        self._step_batch_fn = lib.iris_ctrl_step_batch
        self._sim_plant_fn = lib.iris_ctrl_sim_plant
        self._run_fn = lib.iris_ctrl_run
        self._check_err = self.abi.check_error

    def _require_ptr(self) -> int:
        if self._closed:
            raise RuntimeError("AdaptiveController handle has already been closed")
        return self._state_ptr

    def set_bounds(self, out_min: float, out_max: float) -> None:
        """Configure explicit `[out_min, out_max]` actuation limits."""
        self._require_ptr()
        lo = float(out_min)
        hi = float(out_max)
        if lo > hi:
            lo, hi = hi, lo
        self._state[3] = lo
        self._state[4] = hi

    def step(self, setpoint: float, measured: float, dt: float) -> ControlStepResult:
        """Advance the IRIS PID loop by `dt` seconds and return typed telemetry.

        Every call crosses from Python to IRIS and back, which costs more than
        the arithmetic. Use this when each measurement comes from the outside
        world; for a loop whose ticks are known, `run` or `step_batch` does all
        of them in one call.
        """
        ptr = self._require_ptr()
        output = self._step_buf_fn(ptr, setpoint, measured, dt)
        if output == 0.0:
            self._check_err()
        st = self._state
        return ControlStepResult(output, st[9], st[10] > 0.5, int(st[11]))

    def run(
        self,
        plant: LinearPlant,
        setpoint: Union[float, Iterable[float]],
        dt: float,
        ticks: Optional[int] = None,
    ) -> ControlRun:
        """Run the whole closed loop natively in one call, driving `plant`.

        `setpoint` is one target for `ticks` ticks, or a target per tick. The
        result is what calling `step` once per tick and moving the plant in
        Python gives. `plant` is left in its final state.
        """
        ptr = self._require_ptr()
        if isinstance(setpoint, Real):
            if ticks is None or ticks < 0:
                raise ValueError("`ticks` must say how many ticks to hold one setpoint for")
            targets = array("d", [float(setpoint)]) * ticks
        else:
            targets = setpoint
        sp_owner, sp_ptr, n, _ = as_f64_buffer(targets)
        if ticks is not None and ticks != n:
            raise ValueError(f"`ticks` is {ticks}, but there are {n} setpoints")
        if not dt > 0.0:
            self.abi.lib.iris_checked_div(1, 0)
            self._check_err()
        p = array(
            "d",
            [plant.pos, plant.vel, plant.a11, plant.a12, plant.a21, plant.a22, plant.b1, plant.b2],
        )
        commands, cmd_ptr = _alloc_zero_array_d(n)
        positions, pos_ptr = _alloc_zero_array_d(n)
        if n > 0:
            self._state[12] = float(dt)
            ret = self._run_fn(ptr, p.buffer_info()[0], sp_ptr, cmd_ptr, pos_ptr, n)
            if ret != n:
                self._check_err()
            plant.pos, plant.vel = p[0], p[1]
        _ = sp_owner
        return ControlRun(commands, positions)

    def step_batch(
        self,
        setpoints: Iterable[float],
        measured: Iterable[float],
        dt: float,
        *,
        out: Optional[Any] = None,
    ):
        """Run `n` PID ticks natively over contiguous buffers with one FFI call."""
        ptr = self._require_ptr()
        sp_owner, sp_ptr, n_sp, is_np = as_f64_buffer(setpoints)
        m_owner, m_ptr, n_m, _ = as_f64_buffer(measured)
        if n_sp != n_m:
            self.abi.lib.iris_checked_div(1, 0)
            self._check_err()
        self._state[12] = float(dt)

        if out is not None:
            dst_owner, dst_ptr, _ = as_mut_f64_buffer(out, n_sp)
            if n_sp > 0:
                ret = self._step_batch_fn(ptr, sp_ptr, m_ptr, dst_ptr, n_sp)
                if ret != n_sp:
                    self._check_err()
            elif dt <= 0.0:
                self.abi.lib.iris_checked_div(1, 0)
                self._check_err()
            _ = (sp_owner, m_owner)
            return dst_owner

        if is_np and _NP is not None:
            dst = _NP.empty(n_sp, dtype=_NP.float64)
            if n_sp > 0:
                ret = self._step_batch_fn(ptr, sp_ptr, m_ptr, int(dst.ctypes.data), n_sp)
                if ret != n_sp:
                    self._check_err()
            elif dt <= 0.0:
                self.abi.lib.iris_checked_div(1, 0)
                self._check_err()
            _ = (sp_owner, m_owner)
            return dst

        if n_sp == 0:
            if dt <= 0.0:
                self.abi.lib.iris_checked_div(1, 0)
                self._check_err()
            return _as_given(array("d"), setpoints)
        dst_buf, dst_ptr = _alloc_zero_array_d(n_sp)
        ret = self._step_batch_fn(ptr, sp_ptr, m_ptr, dst_ptr, n_sp)
        if ret != n_sp:
            self._check_err()
        _ = (sp_owner, m_owner)
        return _as_given(dst_buf, setpoints)

    def sim_plant(self, setpoint: float, dt: float, ticks: int) -> float:
        """Simulate `ticks` closed-loop steps (`meas += u * 0.01`) natively in IRIS."""
        ptr = self._require_ptr()
        res = float(self._sim_plant_fn(ptr, float(setpoint), float(dt), int(ticks)))
        if res == 0.0 and ticks > 0:
            self._check_err()
        return res

    def reset(self) -> None:
        """Reset integrator/derivative history while keeping tuning parameters."""
        self._require_ptr()
        for idx in range(6, 12):
            self._state[idx] = 0.0

    def close(self) -> None:
        """Idempotently zero state and invalidate this controller handle."""
        if not self._closed:
            for idx in range(len(self._state)):
                self._state[idx] = 0.0
            self._closed = True

    def __enter__(self) -> "AdaptiveController":
        self._require_ptr()
        return self

    def __exit__(self, exc_type, exc_val, exc_tb) -> None:
        self.close()
