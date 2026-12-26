"""Unit & soak tests for IRIS ctypes integration (Workload A + Workload B)."""

from __future__ import annotations

from array import array
import math
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from iris_bridge import (  # noqa: E402
    AdaptiveController,
    IrisAbi,
    IrisRuntimeError,
    LinearPlant,
    SignalEngine,
    loader,
)
from iris_bridge.abi import as_f64_buffer  # noqa: E402

GAINS = dict(kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0)


class TestIrisCtypesIntegration(unittest.TestCase):
    """Verify C-ABI safety, HKT/const-generic signal kernels, PID control, and soak stability."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.abi = IrisAbi()
        cls.engine = SignalEngine(abi=cls.abi)

    def test_abi_versions(self) -> None:
        self.assertEqual(int(self.abi.lib.iris_shared_abi_version()), 1)
        self.assertEqual(self.engine.abi_version(), 1)

    def test_list_handle_survives_mutation_and_reset(self) -> None:
        # The native list API takes IrisList* directly, unlike the buffer API.
        lib = self.abi.lib
        handle = lib.iris_ctrl_create(2.0, 0.5, 0.1, 10.0, 50.0)
        self.assertTrue(handle)
        try:
            lib.iris_ctrl_set_bounds(handle, -3.0, 3.0)
            self.assertAlmostEqual(lib.iris_ctrl_step(handle, 20.0, 0.0, 0.1), 3.0)
            self.assertAlmostEqual(lib.iris_ctrl_last_error(handle), 20.0)
            self.assertEqual(lib.iris_ctrl_step_count(handle), 1)
            lib.iris_ctrl_reset(handle)
            self.assertEqual(lib.iris_ctrl_step_count(handle), 0)
            self.assertAlmostEqual(lib.iris_ctrl_last_error(handle), 0.0)
        finally:
            lib.iris_ctrl_destroy(handle)
            self.abi.release_list(handle)

    def test_signal_kernels_and_empty_inputs(self) -> None:
        self.assertEqual(self.engine.scale_bias([], 2.0, 5.0), [])
        self.assertEqual(self.engine.fir8([]), [])
        self.assertEqual(self.engine.rms([]), 0.0)
        self.assertEqual(self.engine.dot([], []), 0.0)

        data = [1.0, 2.0, 3.0, 4.0]
        scaled = self.engine.scale_bias(data, 2.5, -1.0)
        self.assertEqual(scaled, [1.5, 4.0, 6.5, 9.0])

        dot = self.engine.dot([1.0, 2.0, 3.0], [4.0, -5.0, 6.0])
        self.assertAlmostEqual(dot, 12.0, places=9)

        rms = self.engine.rms([3.0, -3.0, 3.0, -3.0])
        self.assertAlmostEqual(rms, 3.0, places=9)

        # Constant signal preserves exact DC gain (FIR8 kernel sums to 1.0)
        dc = array("d", [7.25] * 16)
        filtered = self.engine.fir8(dc)
        self.assertEqual(len(filtered), 16)
        for v in filtered:
            self.assertAlmostEqual(v, 7.25, places=9)

        # Step response reflects causal 8-tap smoothing weights
        step = [0.0, 0.0, 0.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0, 10.0]
        step_out = self.engine.fir8(step)
        self.assertAlmostEqual(step_out[3], 0.4, places=9)
        self.assertGreater(step_out[6], step_out[4])
        self.assertAlmostEqual(step_out[-1], 10.0, places=9)

    def test_optional_numpy_roundtrip(self) -> None:
        try:
            import numpy as np  # type: ignore[import-not-found]
        except ImportError:
            return

        arr = np.linspace(0.0, 10.0, 32, dtype=np.float64)
        scaled = self.engine.scale_bias(arr, 3.0, 2.0)
        self.assertEqual(type(scaled).__module__, "numpy")
        self.assertEqual(scaled.dtype, np.float64)
        self.assertTrue(np.allclose(scaled, arr * 3.0 + 2.0, atol=1e-12))

        fir = self.engine.fir8(arr)
        self.assertEqual(type(fir).__module__, "numpy")
        self.assertEqual(len(fir), len(arr))

    def test_runtime_trap_recovery(self) -> None:
        self.assertEqual(self.engine.checked_div(84, 2), 42)
        with self.assertRaises(IrisRuntimeError) as ctx:
            self.engine.checked_div(10, 0)
        self.assertTrue("division" in str(ctx.exception).lower() or "zero" in str(ctx.exception).lower())

        with self.assertRaises(IrisRuntimeError):
            self.engine.dot([1.0], [1.0, 2.0])

        # Subsequent calls continue cleanly after TLS trap reset
        self.assertAlmostEqual(self.engine.dot([2.0, 3.0], [4.0, 5.0]), 23.0, places=9)

    def test_pid_controller_isolation_limits_and_cleanup(self) -> None:
        with AdaptiveController(
            kp=2.0, ki=0.5, kd=0.1, out_limit=10.0, slew_rate=50.0, abi=self.abi
        ) as c1, AdaptiveController(
            kp=1.0, ki=0.0, kd=0.0, out_limit=100.0, slew_rate=0.0, abi=self.abi
        ) as c2:
            r1 = c1.step(setpoint=20.0, measured=0.0, dt=0.1)
            self.assertAlmostEqual(r1.output, 10.0, places=9)
            self.assertTrue(r1.clamped)
            self.assertEqual(r1.step_count, 1)
            self.assertAlmostEqual(r1.error, 20.0, places=9)

            # Second handle has completely independent state and limits
            r2 = c2.step(setpoint=25.0, measured=5.0, dt=0.1)
            self.assertAlmostEqual(r2.output, 20.0, places=9)
            self.assertFalse(r2.clamped)
            self.assertEqual(r2.step_count, 1)

            # Asymmetric bounds override & reset
            c1.set_bounds(-5.0, 3.0)
            r1b = c1.step(setpoint=20.0, measured=0.0, dt=0.1)
            self.assertAlmostEqual(r1b.output, 3.0, places=9)
            self.assertTrue(r1b.clamped)
            self.assertEqual(r1b.step_count, 2)

            c1.reset()
            r1c = c1.step(setpoint=1.0, measured=0.0, dt=0.1)
            self.assertEqual(r1c.step_count, 1)
            self.assertAlmostEqual(r1c.output, 2.05, places=9)
            self.assertFalse(r1c.clamped)

        with self.assertRaises(RuntimeError):
            c1.step(1.0, 0.0, 0.1)

    def test_zero_copy_prealloc_and_batched_pid_parity(self) -> None:
        # Pre-allocated out= buffer works cleanly with zero extra allocations
        src = array("d", [1.0, 2.5, -3.0, 4.5, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0])
        out = array("d", [0.0] * len(src))
        ret = self.engine.scale_bias(src, 2.0, -0.5, out=out)
        self.assertIs(ret, out)
        self.assertEqual(list(out), [1.5, 4.5, -6.5, 8.5, 9.5, 11.5, 13.5, 15.5, 17.5, 19.5])

        fir_out = array("d", [0.0] * len(src))
        self.engine.fir8(src, out=fir_out)
        # Verify zero-copy fir8 matches boxed IRIS iris_signal_fir8 bit-for-bit
        in_ptr = self.abi.f64_list_from_sequence(src)
        boxed_ptr = None
        try:
            boxed_ptr = self.abi.lib.iris_signal_fir8(in_ptr)
            self.abi.check_error()
            boxed_arr = self.abi.f64_list_to_array(boxed_ptr)
            for a, b in zip(fir_out, boxed_arr):
                self.assertAlmostEqual(a, b, places=12)
        finally:
            self.abi.release_list(boxed_ptr)
            self.abi.release_list(in_ptr)

        # Verify step_batch & sim_plant match single-tick step()
        sps = array("d", [20.0] * 12)
        meas = array("d", [float(i) for i in range(12)])
        with AdaptiveController(
            kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=self.abi
        ) as c_seq, AdaptiveController(
            kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=self.abi
        ) as c_batch:
            seq_cmds = [c_seq.step(sp, m, 0.05).output for sp, m in zip(sps, meas)]
            batch_cmds = c_batch.step_batch(sps, meas, 0.05)
            for a, b in zip(seq_cmds, batch_cmds):
                self.assertAlmostEqual(a, b, places=12)

        with AdaptiveController(
            kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=self.abi
        ) as c_loop, AdaptiveController(
            kp=2.2, ki=0.9, kd=0.55, out_limit=40.0, slew_rate=180.0, abi=self.abi
        ) as c_native:
            m = 0.0
            for _ in range(100):
                m += c_loop.step(50.0, m, 0.05).output * 0.01
            m_native = c_native.sim_plant(50.0, 0.05, 100)
            self.assertAlmostEqual(m, m_native, places=12)

    def _assert_run_matches_steps(self, plant, targets, dt, move) -> None:
        """`run` against `step` once per tick, with `move(cmd, pos, vel)` the plant."""
        with AdaptiveController(**GAINS, abi=self.abi) as stepped, AdaptiveController(
            **GAINS, abi=self.abi
        ) as whole:
            pos, vel = plant.pos, plant.vel
            commands, positions = [], []
            for target in targets:
                res = stepped.step(target, pos, dt)
                pos, vel = move(res.output, pos, vel)
                commands.append(res.output)
                positions.append(pos)
            got = whole.run(plant, targets, dt)
            self.assertEqual(len(got.commands), len(targets))
            for a, b in zip(commands, got.commands):
                self.assertAlmostEqual(a, b, places=9)
            for a, b in zip(positions, got.positions):
                self.assertAlmostEqual(a, b, places=9)
            self.assertAlmostEqual(plant.pos, pos, places=9)
            self.assertAlmostEqual(plant.vel, vel, places=9)
            # The controllers are left in the same state: the next tick agrees.
            self.assertAlmostEqual(
                stepped.step(1.0, pos, dt).output, whole.step(1.0, pos, dt).output, places=9
            )
            # The commands move, saturate and settle: not a loop of zeros.
            self.assertGreater(max(got.commands), 39.0)
            self.assertGreater(len(set(got.commands)), 20)

    def test_whole_loop_in_one_call_matches_step_per_tick(self) -> None:
        dt = 0.05
        targets = array("d", [50.0] * 150 + [20.0] * 150)
        self._assert_run_matches_steps(
            LinearPlant.integrator(0.01), targets, dt, lambda u, p, v: (p + u * 0.01, 0.0)
        )
        self._assert_run_matches_steps(
            LinearPlant.first_order(0.5, dt, pos=3.0),
            targets,
            dt,
            lambda u, p, v: (p + (u - 0.5 * p) * dt, 0.0),
        )

        def mass(u, p, v):
            v += (u - 1.4 * v - 0.15 * p) * dt
            return p + v * dt, v

        self._assert_run_matches_steps(
            LinearPlant.mass_damper(1.4, 0.15, dt, pos=1.0, vel=-2.0), targets, dt, mass
        )

    def test_run_resumes_and_rejects_bad_arguments(self) -> None:
        with AdaptiveController(**GAINS, abi=self.abi) as once, AdaptiveController(
            **GAINS, abi=self.abi
        ) as twice:
            a, b = LinearPlant.integrator(0.01), LinearPlant.integrator(0.01)
            full = once.run(a, 50.0, 0.05, ticks=200)
            first = twice.run(b, 50.0, 0.05, ticks=80)
            rest = twice.run(b, 50.0, 0.05, ticks=120)
            self.assertEqual(full.positions, first.positions + rest.positions)
            self.assertEqual(once.step(0.0, 0.0, 0.05).step_count, 201)
            self.assertAlmostEqual(
                full.positions[-1], AdaptiveController(**GAINS, abi=self.abi).sim_plant(50.0, 0.05, 200)
            )
            self.assertEqual(len(once.run(a, [], 0.05).commands), 0)
            with self.assertRaises(ValueError):
                once.run(a, 50.0, 0.05)
            with self.assertRaises(ValueError):
                once.run(a, [1.0, 2.0], 0.05, ticks=3)
            with self.assertRaises(IrisRuntimeError):
                once.run(a, 50.0, 0.0, ticks=5)

    def test_sequences_convert_and_arrays_are_not_copied(self) -> None:
        for values in ([1, 2.5, True], (1, 2.5, 1.0), iter([1.0, 2.5, 1.0]), array("f", [1, 2.5, 1])):
            self.assertEqual(self.engine.scale_bias(values, 2.0, 0.0), [2.0, 5.0, 2.0])
        # Bytes are numbers 0..255, not the memory of doubles.
        self.assertEqual(self.engine.scale_bias(bytes(range(8)), 1.0, 0.0), [float(i) for i in range(8)])
        with self.assertRaises(TypeError):
            self.engine.rms(["1.0"])
        # An array comes back as an array, a list as a list.
        halves = array("d", [0.5, 1.5])
        self.assertEqual(self.engine.scale_bias(halves, 2.0, 1.0), array("d", [2.0, 4.0]))
        self.assertEqual(self.engine.fir8(array("d")), array("d"))
        self.assertEqual(self.engine.fir8([2.0, 2.0]), self.engine.fir8(array("d", [2.0, 2.0])).tolist())
        a = array("d", [1.0, 2.0])
        owner, ptr, n, _ = as_f64_buffer(a)
        self.assertIs(owner, a)
        self.assertEqual((ptr, n), a.buffer_info())

    def test_library_older_than_its_source_is_rebuilt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "iris_core").mkdir()
            (root / "dist").mkdir()
            source = root / "iris_core" / "lib.iris"
            lib = root / "dist" / loader.shared_lib_filename()
            source.write_text("")
            lib.write_bytes(b"")
            with mock.patch.object(loader, "project_root", return_value=root), mock.patch.object(
                loader, "build_shared_library", side_effect=lambda out: out
            ) as build, mock.patch.dict(os.environ):
                os.environ.pop("IRIS_PY_CTYPES_LIB", None)
                os.utime(source, (1000, 1000))
                os.utime(lib, (2000, 2000))
                self.assertEqual(loader.resolve_library_path(), lib)
                build.assert_not_called()
                os.utime(source, (3000, 3000))
                self.assertEqual(loader.resolve_library_path(), lib)
                build.assert_called_once_with(lib)

    def test_soak_5000_iterations(self) -> None:
        waveform = array("d", (math.sin(0.1 * i) for i in range(64)))
        with AdaptiveController(
            kp=1.5, ki=0.2, kd=0.05, out_limit=20.0, slew_rate=100.0, abi=self.abi
        ) as ctrl:
            measured = 0.0
            for step_idx in range(5_000):
                scaled = self.engine.scale_bias(waveform, 1.0, 0.0)
                filtered = self.engine.fir8(scaled)
                self.assertEqual(len(filtered), 64)
                res = ctrl.step(setpoint=10.0, measured=measured, dt=0.02)
                self.assertEqual(res.step_count, step_idx + 1)
                measured += (res.output - 0.5 * measured) * 0.02
            self.assertAlmostEqual(measured, 10.0, delta=0.5)


if __name__ == "__main__":
    unittest.main()
