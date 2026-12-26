"""Small ownership boundary for the Atlas IRIS shared library."""
from __future__ import annotations

import ctypes as c
import math
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from threading import Lock

ROOT = Path(__file__).resolve().parent
SOURCE = ROOT / "core" / "engine.iris"
EXT = {"win32": "dll", "darwin": "dylib"}.get(sys.platform, "so")
LIB = ROOT / "build" / ("atlas_v2." + EXT)
LOCK = Lock()


def build(force=False):
    if not force and LIB.exists() and LIB.stat().st_mtime_ns >= SOURCE.stat().st_mtime_ns:
        return LIB
    compiler = os.getenv("IRIS_BIN")
    if not compiler:
        for mode in ("debug", "release"):
            path = ROOT.parents[1] / "target" / mode / ("iris.exe" if os.name == "nt" else "iris")
            if path.is_file():
                compiler = str(path)
                break
    compiler = compiler or shutil.which("iris")
    if not compiler:
        raise RuntimeError("Set IRIS_BIN to the IRIS compiler, then run atlas.py build")
    LIB.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=LIB.parent) as work:
        output = Path(work) / LIB.name
        subprocess.run([compiler, "build", "--shared", "--no-cache", "--strict-ownership",
                        "--strict-effects", str(SOURCE), "-o", str(output)], check=True,
                       stdout=sys.stderr)
        output.replace(LIB)
    return LIB


class Kernel:
    def __init__(self):
        self.lib = c.CDLL(str(build()))
        ptr, num, vec = c.c_void_p, c.c_int64, c.POINTER(c.c_double)
        for name, result, args in (
            ("iris_shared_list_from_f64", ptr, [vec, num]),
            ("iris_shared_list_to_f64", num, [ptr, vec, num]),
            ("iris_shared_list_len", num, [ptr]),
            ("iris_shared_release_list", None, [ptr]),
            ("iris_shared_last_error", c.c_char_p, []),
            ("iris_shared_clear_error", None, []),
            ("atlas_version", num, []),
            ("atlas_priority", c.c_double, [c.c_double] * 4),
            ("atlas_calibrate", num, [ptr] * 2),
            ("atlas_guard", num, [ptr] * 2),
            ("atlas_assign", num, [num] * 4),
            ("atlas_review", ptr, [ptr] * 2),
            ("atlas_step", ptr, [ptr] * 3),
        ):
            fn = getattr(self.lib, name)
            fn.argtypes, fn.restype = args, result
        if self.lib.atlas_version() != 2:
            raise RuntimeError("Atlas ABI mismatch")

    def _check(self):
        err = self.lib.iris_shared_last_error()
        if err:
            self.lib.iris_shared_clear_error()
            raise RuntimeError(err.decode(errors="replace"))

    def assign(self, stage, track, bucket, paused):
        with LOCK:
            value = self.lib.atlas_assign(stage, track, bucket, paused)
            self._check()
            if value not in (2, 5, 6):
                raise RuntimeError("IRIS returned an invalid policy")
            return value

    def _call(self, fn, width, inputs):
        handles = []
        with LOCK:
            try:
                for seq in inputs:
                    if not all(map(math.isfinite, seq)):
                        raise ValueError("non-finite observation")
                    data = (c.c_double * len(seq))(*seq)
                    handle = self.lib.iris_shared_list_from_f64(data, len(seq))
                    if not handle:
                        raise MemoryError("IRIS input")
                    handles.append(handle)
                result = fn(*handles)
                if width == 0:
                    self._check()
                    return int(result)
                if result:
                    handles.append(result)
                self._check()
                if not result or self.lib.iris_shared_list_len(result) != width:
                    raise ValueError("IRIS rejected telemetry or invalid state")
                output = (c.c_double * width)()
                self.lib.iris_shared_list_to_f64(result, output, width)
                self._check()
                if not all(map(math.isfinite, output)):
                    raise RuntimeError("invalid numerical result")
                return list(output)
            finally:
                for handle in reversed(handles):
                    self.lib.iris_shared_release_list(handle)

    def step(self, event, state, totals):
        return self._call(self.lib.atlas_step, 47, (event, state, totals))

    def review(self, control, delta):
        return list(map(int, self._call(self.lib.atlas_review, 5, (control, delta))))

    def calibrate(self, a, b):
        return self._call(self.lib.atlas_calibrate, 0, (a, b))

    def guard(self, week, cycle):
        return self._call(self.lib.atlas_guard, 0, (week, cycle))

    def priority(self, inflation, cost, size, recent):
        with LOCK:
            value = self.lib.atlas_priority(inflation, cost, size, recent)
            self._check()
            if not math.isfinite(value) or value < inflation:
                raise ValueError("invalid cache rank")
            return value
