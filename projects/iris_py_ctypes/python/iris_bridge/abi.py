"""Low-level ctypes ABI bindings, zero-copy buffer adapters, and trap propagation."""

from __future__ import annotations

from array import array
import ctypes
from pathlib import Path
from typing import Any, Iterable, Optional

from .loader import load_library

try:
    import numpy as _NP  # type: ignore[import-not-found]
except ImportError:
    _NP = None  # type: ignore[assignment]

EXPECTED_SHARED_ABI_VERSION = 1
EXPECTED_SIGNAL_ABI_VERSION = 1


class IrisAbiError(RuntimeError):
    """Raised when the loaded shared library ABI version does not match."""


class IrisRuntimeError(RuntimeError):
    """Raised when an IRIS native trap is reported via `iris_shared_last_error`."""


def _is_numpy_ndarray(values: object) -> bool:
    """Return True if `values` is a NumPy ndarray without requiring NumPy."""
    if _NP is not None and isinstance(values, _NP.ndarray):
        return True
    t = type(values)
    return t.__module__ == "numpy" and t.__name__ == "ndarray"


def as_f64_buffer(values: Iterable[float]) -> tuple[Any, int, int, bool]:
    """Return `(owner_ref, raw_ptr_int, length, is_numpy)` with zero copy when possible."""
    if _NP is not None and isinstance(values, _NP.ndarray):
        arr = (
            values
            if (values.dtype == _NP.float64 and values.flags.c_contiguous)
            else _NP.ascontiguousarray(values, dtype=_NP.float64)
        )
        n = int(arr.size)
        return arr, (int(arr.ctypes.data) if n > 0 else 0), n, True
    if isinstance(values, array) and values.typecode == "d":
        n = len(values)
        ptr = values.buffer_info()[0] if n > 0 else 0
        return values, ptr, n, False
    # A list has to be copied out of Python objects one number at a time.
    # `array` does that in C; a generator made it twice as slow as the work
    # it was for. Pass an `array('d')` (or a NumPy array) to skip the copy.
    if isinstance(values, (bytes, bytearray, memoryview)):
        # `array('d', b"..")` would read the bytes as raw doubles.
        values = memoryview(values).tolist()
    buf = array("d", values)
    n = len(buf)
    ptr = buf.buffer_info()[0] if n > 0 else 0
    return buf, ptr, n, False


def as_mut_f64_buffer(buf: Any, required_len: int) -> tuple[Any, int, bool]:
    """Validate and unwrap a writable contiguous `float64` buffer `(owner, ptr, is_numpy)`."""
    if _NP is not None and isinstance(buf, _NP.ndarray):
        if buf.dtype != _NP.float64 or not buf.flags.c_contiguous or not buf.flags.writeable:
            raise TypeError("`out` NumPy array must be writeable C-contiguous float64")
        if int(buf.size) < required_len:
            raise ValueError(f"`out` buffer length {buf.size} < required {required_len}")
        ptr = int(buf.ctypes.data) if required_len > 0 else 0
        return buf, ptr, True
    if isinstance(buf, array) and buf.typecode == "d":
        if len(buf) < required_len:
            raise ValueError(f"`out` array('d') length {len(buf)} < required {required_len}")
        ptr = buf.buffer_info()[0] if required_len > 0 else 0
        return buf, ptr, False
    raise TypeError("`out` must be a writeable C-contiguous float64 ndarray or array('d')")


class IrisAbi:
    """Strict `argtypes`/`restype` ctypes bindings over `iris_py_ctypes`."""

    def __init__(
        self,
        lib_path: Optional[Path | str] = None,
        *,
        auto_build: bool = True,
    ) -> None:
        self.lib, self.path = load_library(lib_path=lib_path, auto_build=auto_build)
        self._bind_symbols()
        self._verify_versions()

    def _bind_symbols(self) -> None:
        c = ctypes
        lib = self.lib

        # Shared C-ABI runtime helpers emitted by `iris build --shared`
        lib.iris_shared_abi_version.argtypes = []
        lib.iris_shared_abi_version.restype = c.c_int64

        lib.iris_shared_last_error.argtypes = []
        lib.iris_shared_last_error.restype = c.c_char_p

        lib.iris_shared_clear_error.argtypes = []
        lib.iris_shared_clear_error.restype = None

        lib.iris_shared_free_str.argtypes = [c.c_void_p]
        lib.iris_shared_free_str.restype = None

        lib.iris_shared_list_from_f64.argtypes = [c.POINTER(c.c_double), c.c_int64]
        lib.iris_shared_list_from_f64.restype = c.c_void_p

        lib.iris_shared_list_to_f64.argtypes = [c.c_void_p, c.POINTER(c.c_double), c.c_int64]
        lib.iris_shared_list_to_f64.restype = c.c_int64

        lib.iris_shared_list_len.argtypes = [c.c_void_p]
        lib.iris_shared_list_len.restype = c.c_int64

        lib.iris_shared_release_list.argtypes = [c.c_void_p]
        lib.iris_shared_release_list.restype = None

        # Workload A (boxed IrisList* exports)
        lib.iris_signal_abi_version.argtypes = []
        lib.iris_signal_abi_version.restype = c.c_int64

        lib.iris_signal_scale_bias.argtypes = [c.c_void_p, c.c_double, c.c_double]
        lib.iris_signal_scale_bias.restype = c.c_void_p

        lib.iris_signal_dot.argtypes = [c.c_void_p, c.c_void_p]
        lib.iris_signal_dot.restype = c.c_double

        lib.iris_signal_rms.argtypes = [c.c_void_p]
        lib.iris_signal_rms.restype = c.c_double

        lib.iris_signal_fir8.argtypes = [c.c_void_p]
        lib.iris_signal_fir8.restype = c.c_void_p

        lib.iris_checked_div.argtypes = [c.c_int64, c.c_int64]
        lib.iris_checked_div.restype = c.c_int64

        # Workload A (zero-copy &[f64] / &mut [f64] SIMD-ready kernels)
        lib.iris_buf_scale_bias.argtypes = [c.c_void_p, c.c_void_p, c.c_int64, c.c_double, c.c_double]
        lib.iris_buf_scale_bias.restype = c.c_int64

        lib.iris_buf_fir8.argtypes = [c.c_void_p, c.c_void_p, c.c_int64]
        lib.iris_buf_fir8.restype = c.c_int64

        lib.iris_buf_dot.argtypes = [c.c_void_p, c.c_void_p, c.c_int64]
        lib.iris_buf_dot.restype = c.c_double

        lib.iris_buf_rms.argtypes = [c.c_void_p, c.c_int64]
        lib.iris_buf_rms.restype = c.c_double

        # Workload B (boxed IrisList* exports + zero-alloc &[f64] / batched rollout exports)
        lib.iris_ctrl_create.argtypes = [
            c.c_double,
            c.c_double,
            c.c_double,
            c.c_double,
            c.c_double,
        ]
        lib.iris_ctrl_create.restype = c.c_void_p

        lib.iris_ctrl_set_bounds.argtypes = [c.c_void_p, c.c_double, c.c_double]
        lib.iris_ctrl_set_bounds.restype = None

        lib.iris_ctrl_step.argtypes = [c.c_void_p, c.c_double, c.c_double, c.c_double]
        lib.iris_ctrl_step.restype = c.c_double

        lib.iris_ctrl_last_error.argtypes = [c.c_void_p]
        lib.iris_ctrl_last_error.restype = c.c_double

        lib.iris_ctrl_last_clamped.argtypes = [c.c_void_p]
        lib.iris_ctrl_last_clamped.restype = c.c_uint8

        lib.iris_ctrl_step_count.argtypes = [c.c_void_p]
        lib.iris_ctrl_step_count.restype = c.c_int64

        lib.iris_ctrl_reset.argtypes = [c.c_void_p]
        lib.iris_ctrl_reset.restype = None

        lib.iris_ctrl_destroy.argtypes = [c.c_void_p]
        lib.iris_ctrl_destroy.restype = None

        lib.iris_ctrl_step_buf.argtypes = [c.c_void_p, c.c_double, c.c_double, c.c_double]
        lib.iris_ctrl_step_buf.restype = c.c_double

        lib.iris_ctrl_step_batch.argtypes = [
            c.c_void_p,
            c.c_void_p,
            c.c_void_p,
            c.c_void_p,
            c.c_int64,
        ]
        lib.iris_ctrl_step_batch.restype = c.c_int64

        lib.iris_ctrl_run.argtypes = [
            c.c_void_p,
            c.c_void_p,
            c.c_void_p,
            c.c_void_p,
            c.c_void_p,
            c.c_int64,
        ]
        lib.iris_ctrl_run.restype = c.c_int64

        lib.iris_ctrl_sim_plant.argtypes = [c.c_void_p, c.c_double, c.c_double, c.c_int64]
        lib.iris_ctrl_sim_plant.restype = c.c_double

    def _verify_versions(self) -> None:
        shared_ver = int(self.lib.iris_shared_abi_version())
        if shared_ver != EXPECTED_SHARED_ABI_VERSION:
            raise IrisAbiError(
                f"Expected iris_shared ABI v{EXPECTED_SHARED_ABI_VERSION}, got v{shared_ver}"
            )
        domain_ver = int(self.lib.iris_signal_abi_version())
        self.check_error()
        if domain_ver != EXPECTED_SIGNAL_ABI_VERSION:
            raise IrisAbiError(
                f"Expected iris_signal ABI v{EXPECTED_SIGNAL_ABI_VERSION}, got v{domain_ver}"
            )

    def check_error(self) -> None:
        """Raise `IrisRuntimeError` if an IRIS thread-local error trap fired."""
        raw = self.lib.iris_shared_last_error()
        if raw:
            msg = raw.decode("utf-8", errors="replace")
            self.lib.iris_shared_clear_error()
            if msg:
                raise IrisRuntimeError(msg)

    def f64_list_from_sequence(self, values: Iterable[float]) -> ctypes.c_void_p:
        """Marshal Python floats, `array('d')`, or contiguous `float64` ndarray into `IrisList*`."""
        owner, ptr_int, n, _ = as_f64_buffer(values)
        ptr = ctypes.cast(ptr_int, ctypes.POINTER(ctypes.c_double)) if n > 0 else None
        handle = self.lib.iris_shared_list_from_f64(ptr, n)
        _ = owner
        if not handle:
            raise MemoryError("iris_shared_list_from_f64 returned NULL")
        return ctypes.c_void_p(handle)

    def f64_list_to_array(self, list_ptr: ctypes.c_void_p) -> array[float]:
        """Copy an `IrisList*` of `f64` values into a Python `array('d')`."""
        if not list_ptr:
            return array("d")
        n = int(self.lib.iris_shared_list_len(list_ptr))
        if n <= 0:
            return array("d")
        out = array("d")
        out.frombytes(b"\x00" * (8 * n))
        addr, _ = out.buffer_info()
        dst_ptr = ctypes.cast(addr, ctypes.POINTER(ctypes.c_double))
        self.lib.iris_shared_list_to_f64(list_ptr, dst_ptr, n)
        return out

    def release_list(self, list_ptr: Optional[ctypes.c_void_p | int]) -> None:
        """Release an owned `IrisList*` handle safely."""
        if list_ptr:
            self.lib.iris_shared_release_list(list_ptr)
