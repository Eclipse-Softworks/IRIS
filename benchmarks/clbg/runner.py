#!/usr/bin/env python3
"""Cross-language benchmark runner for IRIS (official + CLBG canonical suites).

Enforces the five controlled-benchmarking controls:
1. Hardware: identical CPU affinity pinning, explicit scope labeling, active power plan check, cooldown, round-robin interleaving.
2. Warm-up: separate ahead-of-time compile + post-compile settle pause + explicit unmeasured warm-up iterations.
3. Statistical quality: uniform sample counts per execution class, median, IQR, stddev, CV%, min/max, and gated p95/p99 (n >= min_percentile_samples).
4. Memory: Peak RSS, Retained Private Bytes (PROCESS_MEMORY_COUNTERS_EX), and IRIS_MEM_REPORT heap/leak audit.
5. Correctness: strict IEEE-754 (no FMA contraction), single canonical reference checksum per suite, and cross-language output agreement.
"""

from __future__ import annotations

import argparse
import ctypes
from ctypes import wintypes
from dataclasses import asdict, dataclass
import json
import math
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import time
from typing import Dict, List, Optional, Tuple


ABOVE_NORMAL_PRIORITY_CLASS = 0x00008000
HIGH_PRIORITY_CLASS = 0x00000080


class PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


def _filetime_to_ms(ft: wintypes.FILETIME) -> float:
    ticks = (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)
    return ticks / 10_000.0


def get_process_metrics(handle: int) -> Tuple[float, float, int, float, float, float]:
    """Return (peak_rss_mb, retained_priv_mb, page_faults, user_ms, kernel_ms, cpu_cycles_m)."""
    if not handle or os.name != "nt":
        return 0.0, 0.0, 0, 0.0, 0.0, 0.0
    peak_rss = 0.0
    retained_priv = 0.0
    page_faults = 0
    user_ms = 0.0
    kernel_ms = 0.0
    cpu_cycles_m = 0.0
    try:
        counters = PROCESS_MEMORY_COUNTERS_EX()
        counters.cb = ctypes.sizeof(PROCESS_MEMORY_COUNTERS_EX)
        if ctypes.windll.psapi.GetProcessMemoryInfo(
            handle, ctypes.byref(counters), ctypes.sizeof(counters)
        ):
            mib = 1024.0 * 1024.0
            peak_rss = counters.PeakWorkingSetSize / mib
            retained_priv = counters.PrivateUsage / mib
            page_faults = int(counters.PageFaultCount)
    except Exception:
        pass
    try:
        creation = wintypes.FILETIME()
        exit_t = wintypes.FILETIME()
        kernel = wintypes.FILETIME()
        user = wintypes.FILETIME()
        if ctypes.windll.kernel32.GetProcessTimes(
            handle,
            ctypes.byref(creation),
            ctypes.byref(exit_t),
            ctypes.byref(kernel),
            ctypes.byref(user),
        ):
            user_ms = _filetime_to_ms(user)
            kernel_ms = _filetime_to_ms(kernel)
    except Exception:
        pass
    try:
        cycles = ctypes.c_uint64(0)
        if ctypes.windll.kernel32.QueryProcessCycleTime(handle, ctypes.byref(cycles)):
            cpu_cycles_m = float(cycles.value) / 1_000_000.0
    except Exception:
        pass
    return peak_rss, retained_priv, page_faults, user_ms, kernel_ms, cpu_cycles_m


def parse_affinity_mask(raw: str) -> int:
    return int(raw, 0)


def apply_cpu_affinity(mask: int) -> Tuple[bool, str]:
    """Pin current runner process to CPU affinity mask so all children inherit it."""
    if mask <= 0 or os.name != "nt":
        return False, "unpinned"
    try:
        kernel32 = ctypes.windll.kernel32
        kernel32.GetCurrentProcess.restype = wintypes.HANDLE
        kernel32.SetProcessAffinityMask.argtypes = [wintypes.HANDLE, ctypes.c_size_t]
        kernel32.SetProcessAffinityMask.restype = wintypes.BOOL
        proc = kernel32.GetCurrentProcess()
        ok = bool(kernel32.SetProcessAffinityMask(proc, mask))
        return ok, f"0x{mask:X}"
    except Exception as exc:
        return False, f"error ({exc})"


def describe_affinity_scope(mask: int, pinned_ok: bool, total_logical_cores: int) -> Tuple[int, str, str]:
    """Return (affinity_logical_cores, affinity_mode, scope_note)."""
    if mask > 0 and pinned_ok:
        pinned_cores = bin(mask).count("1")
        if pinned_cores == 1:
            mode = "single_logical_core_pinned"
            note = (
                f"Single-threaded workloads pinned to 1 logical processor (mask=0x{mask:X} "
                f"of {total_logical_cores} logical cores). These results measure single-logical-core "
                "execution, NOT multicore scaling performance."
            )
        else:
            mode = "multi_logical_core_pinned"
            note = (
                f"Single-threaded workloads pinned to {pinned_cores} logical processors "
                f"(mask=0x{mask:X} of {total_logical_cores} logical cores); single-threaded throughput only."
            )
        return pinned_cores, mode, note

    mode = "unpinned_all_cores"
    note = (
        f"Single-threaded workloads unpinned across all {total_logical_cores} logical processors; "
        "single-threaded throughput only (NOT multicore scaling)."
    )
    return total_logical_cores, mode, note


class _PDH_FMT_COUNTERVALUE_U(ctypes.Union):
    _fields_ = [
        ("longValue", ctypes.c_long),
        ("doubleValue", ctypes.c_double),
        ("largeValue", ctypes.c_longlong),
        ("AnsiStringValue", ctypes.c_char_p),
        ("WideStringValue", ctypes.c_wchar_p),
    ]


class PDH_FMT_COUNTERVALUE(ctypes.Structure):
    _fields_ = [
        ("CStatus", wintypes.DWORD),
        ("u", _PDH_FMT_COUNTERVALUE_U),
    ]


class _HARDWARE_COUNTER_DATA(ctypes.Structure):
    _fields_ = [
        ("Type", wintypes.DWORD),
        ("Reserved", wintypes.DWORD),
        ("Value", ctypes.c_uint64),
    ]


class _PERFORMANCE_DATA(ctypes.Structure):
    _fields_ = [
        ("Size", wintypes.USHORT),
        ("Version", ctypes.c_ubyte),
        ("HwCountersCount", ctypes.c_ubyte),
        ("ContextSwitchCount", wintypes.ULONG),
        ("WaitReasonBitMap", ctypes.c_uint64),
        ("CycleTime", ctypes.c_uint64),
        ("RetryCount", wintypes.ULONG),
        ("Reserved", wintypes.ULONG),
        ("HwCounters", _HARDWARE_COUNTER_DATA * 16),
    ]


def probe_pmu_status() -> Dict[str, object]:
    """Probe Win32 ThreadProfiling/PMU visibility honestly per iris-claims."""
    if os.name != "nt":
        return {"supported": False, "pmu_status": "non_windows_unprobed"}
    try:
        k32 = ctypes.windll.kernel32
        shell32 = ctypes.windll.shell32
        k32.GetCurrentThread.restype = wintypes.HANDLE
        k32.EnableThreadProfiling.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            ctypes.c_uint64,
            ctypes.POINTER(wintypes.HANDLE),
        ]
        k32.EnableThreadProfiling.restype = wintypes.DWORD
        k32.ReadThreadProfilingData.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            ctypes.POINTER(_PERFORMANCE_DATA),
        ]
        k32.ReadThreadProfilingData.restype = wintypes.DWORD
        k32.DisableThreadProfiling.argtypes = [wintypes.HANDLE]
        k32.DisableThreadProfiling.restype = wintypes.DWORD
        is_admin = bool(shell32.IsUserAnAdmin())
        perf_handle = wintypes.HANDLE()
        en_rc = int(k32.EnableThreadProfiling(k32.GetCurrentThread(), 0x1, 0xFFFF, ctypes.byref(perf_handle)))
        if en_rc != 0:
            return {"is_admin": is_admin, "enable_rc": en_rc, "pmu_status": f"thread_profiling_err_{en_rc}"}
        acc = 0
        for i in range(5000):
            acc += (i * 3) ^ 7
        pdata = _PERFORMANCE_DATA()
        pdata.Size = ctypes.sizeof(_PERFORMANCE_DATA)
        rd_rc = int(k32.ReadThreadProfilingData(perf_handle, 0x3, ctypes.byref(pdata)))
        k32.DisableThreadProfiling(perf_handle)
        hw_cnt = int(pdata.HwCountersCount) if rd_rc == 0 else 0
        return {
            "is_admin": is_admin,
            "thread_profiling_rc": rd_rc,
            "hw_counters_count": hw_cnt,
            "pmu_status": "ring0_pmc_active" if hw_cnt > 0 else "ring0_pmc_disabled_unprivileged",
            "dummy": acc & 1,
        }
    except Exception as exc:
        return {"pmu_status": f"probe_error: {exc}"}


class PdhTelemetry:
    """Low-overhead (~0.6ms) Windows PDH reader for CPU temp, clock, and context switches."""

    PDH_FMT_DOUBLE = 0x00000200

    def __init__(self, affinity_mask: int) -> None:
        self.available = False
        self._query = wintypes.HANDLE()
        self._h_temp = wintypes.HANDLE()
        self._h_perf = wintypes.HANDLE()
        self._h_freq = wintypes.HANDLE()
        self._h_ctx = wintypes.HANDLE()
        self._pdh = None
        if os.name != "nt":
            return
        try:
            pdh = ctypes.windll.pdh
            pdh.PdhOpenQueryW.argtypes = [wintypes.LPCWSTR, ctypes.c_void_p, ctypes.POINTER(wintypes.HANDLE)]
            pdh.PdhOpenQueryW.restype = wintypes.LONG
            pdh.PdhAddEnglishCounterW.argtypes = [wintypes.HANDLE, wintypes.LPCWSTR, ctypes.c_void_p, ctypes.POINTER(wintypes.HANDLE)]
            pdh.PdhAddEnglishCounterW.restype = wintypes.LONG
            pdh.PdhCollectQueryData.argtypes = [wintypes.HANDLE]
            pdh.PdhCollectQueryData.restype = wintypes.LONG
            pdh.PdhGetFormattedCounterValue.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(PDH_FMT_COUNTERVALUE)]
            pdh.PdhGetFormattedCounterValue.restype = wintypes.LONG
            pdh.PdhCloseQuery.argtypes = [wintypes.HANDLE]
            pdh.PdhCloseQuery.restype = wintypes.LONG
            if pdh.PdhOpenQueryW(None, None, ctypes.byref(self._query)) != 0:
                return
            self._pdh = pdh
            core_idx = ((affinity_mask & -affinity_mask).bit_length() - 1) if affinity_mask > 0 else 0
            pdh.PdhAddEnglishCounterW(self._query, r"\Thermal Zone Information(\_TZ.TZ00)\High Precision Temperature", None, ctypes.byref(self._h_temp))
            perf_path = f"\\Processor Information(0,{core_idx})\\% Processor Performance"
            freq_path = f"\\Processor Information(0,{core_idx})\\Processor Frequency"
            if pdh.PdhAddEnglishCounterW(self._query, perf_path, None, ctypes.byref(self._h_perf)) != 0:
                pdh.PdhAddEnglishCounterW(self._query, r"\Processor Information(_Total)\% Processor Performance", None, ctypes.byref(self._h_perf))
            if pdh.PdhAddEnglishCounterW(self._query, freq_path, None, ctypes.byref(self._h_freq)) != 0:
                pdh.PdhAddEnglishCounterW(self._query, r"\Processor Information(_Total)\Processor Frequency", None, ctypes.byref(self._h_freq))
            pdh.PdhAddEnglishCounterW(self._query, r"\System\Context Switches/sec", None, ctypes.byref(self._h_ctx))
            pdh.PdhCollectQueryData(self._query)
            time.sleep(0.03)
            pdh.PdhCollectQueryData(self._query)
            self.available = True
        except Exception:
            self.available = False

    def _get_val(self, h: wintypes.HANDLE) -> Optional[float]:
        if not self._pdh or not h:
            return None
        val = PDH_FMT_COUNTERVALUE()
        ctype = wintypes.DWORD(0)
        rc = self._pdh.PdhGetFormattedCounterValue(h, self.PDH_FMT_DOUBLE, ctypes.byref(ctype), ctypes.byref(val))
        if rc != 0 or val.CStatus != 0:
            return None
        return float(val.u.doubleValue)

    def sample(self) -> Tuple[Optional[float], Optional[float], Optional[float]]:
        if not self.available or not self._pdh:
            return None, None, None
        try:
            self._pdh.PdhCollectQueryData(self._query)
            raw_t = self._get_val(self._h_temp)
            temp_c = round(raw_t / 10.0 - 273.15, 2) if (raw_t is not None and raw_t > 2000.0) else None
            perf = self._get_val(self._h_perf)
            freq = self._get_val(self._h_freq)
            eff_mhz = round(freq * (perf / 100.0), 1) if (perf is not None and freq is not None) else None
            ctx_s = self._get_val(self._h_ctx)
            ctx_s = round(ctx_s, 1) if ctx_s is not None else None
            return temp_c, eff_mhz, ctx_s
        except Exception:
            return None, None, None

    def close(self) -> None:
        if self._pdh and self._query:
            try:
                self._pdh.PdhCloseQuery(self._query)
            except Exception:
                pass
            self._query = wintypes.HANDLE()


def wait_for_thermal_ceiling(telemetry: PdhTelemetry, max_temp_c: float, max_wait_s: float) -> Optional[float]:
    if not telemetry.available or max_temp_c <= 0.0:
        return None
    t, _, _ = telemetry.sample()
    if t is None or t <= max_temp_c:
        return t
    deadline = time.perf_counter() + max(0.0, max_wait_s)
    while t is not None and t > max_temp_c and time.perf_counter() < deadline:
        time.sleep(0.5)
        t, _, _ = telemetry.sample()
    return t


def get_hardware_info() -> Dict[str, str]:
    cpu_name = platform.processor() or "unknown"
    if os.name == "nt":
        try:
            import winreg

            with winreg.OpenKey(
                winreg.HKEY_LOCAL_MACHINE,
                r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            ) as k:
                val, _ = winreg.QueryValueEx(k, "ProcessorNameString")
                if val:
                    cpu_name = str(val).strip()
        except Exception:
            pass

    power_scheme = "unknown"
    if os.name == "nt":
        try:
            r = subprocess.run(
                ["powercfg", "/getactivescheme"],
                capture_output=True,
                text=True,
                timeout=5,
            )
            if r.returncode == 0 and r.stdout.strip():
                power_scheme = r.stdout.strip()
        except Exception:
            pass

    return {
        "cpu": cpu_name,
        "logical_cores": str(os.cpu_count() or 0),
        "os": platform.platform(),
        "power_scheme": power_scheme,
    }


def percentile(sorted_vals: List[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return sorted_vals[0]
    rank = (len(sorted_vals) - 1) * (pct / 100.0)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return sorted_vals[lo]
    frac = rank - lo
    return sorted_vals[lo] + frac * (sorted_vals[hi] - sorted_vals[lo])


@dataclass
class BenchEntry:
    suite: str
    group: str
    lang: str
    build_ms: float
    warmups: int
    samples_n: int
    median_ms: float
    p95_ms: Optional[float]
    p99_ms: Optional[float]
    min_ms: float
    max_ms: float
    iqr_ms: float
    stddev_ms: float
    cv_pct: float
    percentiles_valid: bool
    variance_warning: Optional[str]
    samples_ms: List[float]
    ratio_vs_c: float
    user_ms: Optional[float]
    kernel_ms: Optional[float]
    cpu_cycles_m: Optional[float]
    page_faults: Optional[int]
    ratio_user_vs_c: Optional[float]
    ratio_cycles_vs_c: Optional[float]
    stability_note: Optional[str]
    peak_rss_mb: float
    retained_priv_mb: float
    iris_total_allocs: Optional[int]
    iris_total_freed: Optional[int]
    iris_peak_heap_mb: Optional[float]
    iris_retained_bytes: Optional[int]
    iris_rc_live: Optional[int]
    iris_slab_pages: Optional[int]
    iris_slab_mapped_mb: Optional[float]
    status: str
    output: str
    temps_c: Optional[List[float]] = None
    eff_clocks_mhz: Optional[List[float]] = None
    median_temp_c: Optional[float] = None
    max_temp_c: Optional[float] = None
    median_eff_clock_mhz: Optional[float] = None
    min_eff_clock_mhz: Optional[float] = None
    median_sys_ctx_switches_s: Optional[float] = None
    batched_iters: Optional[int] = None
    batched_median_ms: Optional[float] = None
    batched_p95_ms: Optional[float] = None
    batched_cv_pct: Optional[float] = None
    batched_user_ms: Optional[float] = None
    batched_cycles_m: Optional[float] = None
    batched_ratio_vs_c: Optional[float] = None
    batched_ratio_cycles_vs_c: Optional[float] = None


BATCH_ITERS: Dict[str, int] = {
    "sieve": 20,
    "quicksort": 15,
    "matmul": 5,
    "hash_map": 5,
}


REPO_ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = REPO_ROOT / "target" / "bench_clbg"

SUITE_LIST: List[Tuple[str, str, Path]] = [
    ("fib", "official", REPO_ROOT / "benchmarks" / "official" / "suites" / "fib"),
    ("collatz", "official", REPO_ROOT / "benchmarks" / "official" / "suites" / "collatz"),
    ("sieve", "official", REPO_ROOT / "benchmarks" / "official" / "suites" / "sieve"),
    ("matmul", "official", REPO_ROOT / "benchmarks" / "official" / "suites" / "matmul"),
    ("quicksort", "official", REPO_ROOT / "benchmarks" / "official" / "suites" / "quicksort"),
    ("nbody", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "nbody"),
    ("mandelbrot", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "mandelbrot"),
    ("spectral_norm", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "spectral_norm"),
    ("binary_trees", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "binary_trees"),
    ("fannkuch_redux", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "fannkuch_redux"),
    ("hash_map", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "hash_map"),
    ("fasta", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "fasta"),
    ("reverse_complement", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "reverse_complement"),
    ("k_nucleotide", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "k_nucleotide"),
    ("pidigits", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "pidigits"),
    ("regex_redux", "clbg", REPO_ROOT / "benchmarks" / "clbg" / "regex_redux"),
]

# Control 5: single canonical reference checksum per suite under strict IEEE-754 semantics.
REFERENCE_OUTPUTS: Dict[str, str] = {
    "fib": "39088169",
    "collatz": "410011\n448",
    "sieve": "9592",
    "matmul": "0\n122",
    "quicksort": "14984\n2147472790",
    "nbody": "-169075163\n-169083133",
    "mandelbrot": "1588053\n3178022435245",
    "spectral_norm": "1274224152",
    "binary_trees": "131071\n6247776\n65535",
    "fannkuch_redux": "73196\n38",
    "hash_map": "200000\n20000",
    "fasta": "10166745\n221033031",
    "reverse_complement": "10000000\n67096376",
    "k_nucleotide": "218947627\n794560484\n11802 64\n3591 256\n378 4096\n8 138127\n8 139882",
    "pidigits": "8649423196\n673295863",
    "regex_redux": "3\n12\n43\n27\n58\n24\n15\n18\n20\n508411 500000 273927",
}

# Libraries that a C program needs; the other languages bring their own.
C_LIBRARIES: Dict[str, List[str]] = {"regex_redux": ["-lpcre2-8"]}

TITLES: Dict[str, str] = {
    "fib": "Recursive Fibonacci, fib(38)",
    "collatz": "Collatz sequences up to 500,000",
    "sieve": "Sieve of Eratosthenes up to 100,000",
    "matmul": "Multiply two 256 x 256 matrices of 64-bit floats",
    "quicksort": "Sort 100,000 numbers in place",
    "nbody": "N-body: five planets, 5,000,000 steps",
    "mandelbrot": "Mandelbrot, 2,000 x 2,000 points",
    "spectral_norm": "Spectral norm, N = 2,000",
    "binary_trees": "Binary trees, depth 15",
    "fannkuch_redux": "Fannkuch-redux, N = 10",
    "hash_map": "Count 200,000 text keys in a map",
    "fasta": "Fasta: make 10,000,000 letters of DNA",
    "reverse_complement": "Reverse-complement of 10,000,000 letters",
    "k_nucleotide": "K-nucleotide: count pieces of 1,000,000 letters",
    "pidigits": "Pidigits: 3,000 digits of pi",
    "regex_redux": "Regex-redux: 14 patterns in 500,000 letters",
}


def write_page(payload: Dict[str, object], iris_version: str) -> None:
    """Puts the results into README.md, between its two marks."""
    langs = ["C", "Rust", "IRIS", "Python"]
    suites, hw, controls = payload["suites"], payload["hardware"], payload["controls"]
    lines = [
        f"Measured on {time.strftime('%Y-%m-%d')} on an {hw['cpu']} with {iris_version}: the median of "
        f"{controls['compiled_samples']} runs of the compiled programs and {controls['python_samples']} of Python, in milliseconds.",
        "",
        "| Program | " + " | ".join(langs) + " | IRIS / C | Memory of C / IRIS |",
        "| --- |" + " ---: |" * (len(langs) + 2),
    ]
    for suite, title in TITLES.items():
        row = suites.get(suite)
        if row is None:
            continue
        good = {l: row[l] for l in langs if l in row and row[l]["status"] == "PASS"}
        cells = [f"{good[l]['median_ms']:,.1f}" if l in good else "-" for l in langs]
        both = "C" in good and "IRIS" in good
        cells.append(f"{good['IRIS']['median_ms'] / good['C']['median_ms']:.2f}" if both else "-")
        cells.append(f"{good['C']['peak_rss_mb']:.0f} / {good['IRIS']['peak_rss_mb']:.0f} MB" if both else "-")
        lines.append(f"| {title} | " + " | ".join(cells) + " |")
    page = Path(__file__).with_name("README.md")
    text, count = re.subn(
        r"(<!-- results -->\n).*?(<!-- end of results -->)",
        lambda m: m.group(1) + "\n" + "\n".join(lines) + "\n\n" + m.group(2),
        page.read_text(encoding="utf-8"),
        flags=re.S,
    )
    if count != 1:
        raise SystemExit(f"{page} has no place for the results")
    page.write_text(text, encoding="utf-8", newline="\n")
    print(f"Wrote {page}")

MEM_REPORT_RE = re.compile(
    r"IRIS_MEM_REPORT:\s+total_allocs=(\d+)\s+total_freed=(\d+)\s+"
    r"peak_heap_bytes=(\d+)\s+retained_bytes=(\d+)\s+rc_live=(\d+)"
    r"(?:\s+slab_pages=(\d+)\s+slab_bytes=(\d+)(?:\s+alloc_hdr_bytes=(\d+))?)?"
)


def find_iris(override: Optional[str] = None) -> str:
    if override:
        return override
    rel = REPO_ROOT / "target" / "release" / "iris.exe"
    dbg = REPO_ROOT / "target" / "debug" / "iris.exe"
    if rel.is_file():
        return str(rel)
    if dbg.is_file():
        return str(dbg)
    return shutil.which("iris") or "iris"


def find_clang() -> str:
    llvm23 = Path(r"C:\llvm-23.1.1\bin\clang.exe")
    if llvm23.is_file():
        return str(llvm23)
    return shutil.which("clang") or "clang"


def compile_batched_lang(
    suite: str,
    suite_dir: Path,
    lang: str,
    batch_iters: int,
    iris_bin: str,
    clang_bin: str,
) -> Tuple[Optional[List[str]], float, Optional[str]]:
    ext_map = {"C": "c", "Rust": "rs", "IRIS": "iris"}
    src = suite_dir / f"{suite}.{ext_map[lang]}"
    if not src.is_file():
        return None, 0.0, f"missing {src}"
    bdir = OUT_DIR / "batched"
    bdir.mkdir(parents=True, exist_ok=True)
    text = src.read_text(encoding="utf-8")
    bsrc = bdir / f"{suite}_batch.{ext_map[lang]}"
    exe = bdir / f"{suite}_{lang.lower()}_batch.exe"

    if lang == "C":
        wrapped, nsub = re.subn(
            r"\bint\s+main\s*\(\s*(?:void)?\s*\)",
            "static __attribute__((noinline)) int bench_once(void)",
            text,
            count=1,
        )
        if nsub != 1:
            return None, 0.0, f"cannot wrap C main in {src}"
        wrapped += (
            f"\nint main(void) {{\n"
            f"    for (int _bi = 0; _bi < {batch_iters}; _bi++) {{\n"
            f"        int r = bench_once();\n"
            f"        if (r != 0) return r;\n"
            f"    }}\n"
            f"    return 0;\n"
            f"}}\n"
        )
        bsrc.write_text(wrapped, encoding="utf-8")
        cmd = [
            clang_bin, "--target=x86_64-w64-windows-gnu", "-O3", "-mavx2", "-mfma",
            "-ffp-contract=off", "-fomit-frame-pointer", str(bsrc), "-o", str(exe), "-lm",
        ]
    elif lang == "Rust":
        wrapped, nsub = re.subn(
            r"\bfn\s+main\s*\(\s*\)",
            "#[inline(never)] fn bench_once()",
            text,
            count=1,
        )
        if nsub != 1:
            return None, 0.0, f"cannot wrap Rust main in {src}"
        wrapped += (
            f"\nfn main() {{\n"
            f"    for _ in 0..{batch_iters} {{\n"
            f"        std::hint::black_box(bench_once());\n"
            f"    }}\n"
            f"}}\n"
        )
        bsrc.write_text(wrapped, encoding="utf-8")
        cmd = ["rustc", "-C", "opt-level=3", "-C", "target-cpu=native", "-C", "codegen-units=1", str(bsrc), "-o", str(exe)]
    elif lang == "IRIS":
        wrapped, nsub = re.subn(
            r"\bdef\s+main\s*\(\s*\)",
            "def bench_once()",
            text,
            count=1,
        )
        if nsub != 1:
            return None, 0.0, f"cannot wrap IRIS main in {src}"
        wrapped += (
            f"\ndef main() -> i64 {{\n"
            f"    var _bi = 0\n"
            f"    while _bi < {batch_iters} {{\n"
            f"        bench_once()\n"
            f"        _bi = _bi + 1\n"
            f"    }}\n"
            f"    return 0\n"
            f"}}\n"
        )
        bsrc.write_text(wrapped, encoding="utf-8")
        cmd = [iris_bin, "--emit", "binary", "-o", str(exe), str(bsrc)]
    else:
        return None, 0.0, f"unsupported batch lang {lang}"

    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True)
    build_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        return None, build_ms, f"batch compile failed ({proc.returncode}): {(proc.stderr or proc.stdout).strip()}"
    return [str(exe)], build_ms, None


def langs_of(suite_dir: Path, langs: List[str]) -> List[str]:
    """Those of `langs` that the suite has a program for."""
    ext_map = {"C": "c", "Rust": "rs", "IRIS": "iris", "Python": "py"}
    return [lang for lang in langs if (suite_dir / f"{suite_dir.name}.{ext_map[lang]}").is_file()]


def compile_lang(
    suite: str, suite_dir: Path, lang: str, iris_bin: str, clang_bin: str
) -> Tuple[Optional[List[str]], float, Optional[str]]:
    ext_map = {"C": "c", "Rust": "rs", "IRIS": "iris", "Python": "py"}
    src = suite_dir / f"{suite}.{ext_map[lang]}"
    if not src.is_file():
        return None, 0.0, f"missing {src}"

    if lang == "Python":
        return [sys.executable, str(src)], 0.0, None

    exe = OUT_DIR / f"{suite}_{lang.lower()}.exe"
    if lang == "C":
        cmd = [
            clang_bin,
            "--target=x86_64-w64-windows-gnu",
            "-O3",
            "-mavx2",
            "-mfma",
            "-ffp-contract=off",
            "-fomit-frame-pointer",
            str(src),
            "-o",
            str(exe),
            "-lm",
            *C_LIBRARIES.get(suite, []),
        ]
    elif lang == "Rust":
        cmd = [
            "rustc",
            "-C",
            "opt-level=3",
            "-C",
            "target-cpu=native",
            "-C",
            "codegen-units=1",
            str(src),
            "-o",
            str(exe),
        ]
    elif lang == "IRIS":
        cmd = [iris_bin, "--emit", "binary", "-o", str(exe), str(src)]
    else:
        return None, 0.0, f"unknown lang {lang}"

    t0 = time.perf_counter()
    proc = subprocess.run(cmd, capture_output=True, text=True)
    build_ms = (time.perf_counter() - t0) * 1000.0
    if proc.returncode != 0:
        return None, build_ms, f"compile failed ({proc.returncode}): {(proc.stderr or proc.stdout).strip()}"
    return [str(exe)], build_ms, None


@dataclass
class RunSample:
    elapsed_s: float
    stdout: str
    stderr: str
    peak_rss_mb: float
    retained_priv_mb: float
    page_faults: int
    user_ms: float
    kernel_ms: float
    cpu_cycles_m: float
    status: str


def run_once(
    cmd: List[str],
    timeout_s: float = 120.0,
    extra_env: Optional[Dict[str, str]] = None,
    priority: str = "high",
) -> RunSample:
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    creationflags = 0
    if os.name == "nt":
        if priority == "high":
            creationflags = HIGH_PRIORITY_CLASS
        elif priority == "above_normal":
            creationflags = ABOVE_NORMAL_PRIORITY_CLASS
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        env=env,
        creationflags=creationflags,
    )
    handle = int(proc._handle) if hasattr(proc, "_handle") else 0
    try:
        out, err = proc.communicate(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate()
        return RunSample(timeout_s, "", "", 0.0, 0.0, 0, 0.0, 0.0, 0.0, f"timeout>{int(timeout_s)}s")
    elapsed = time.perf_counter() - t0
    peak_rss, retained_priv, page_faults, user_ms, kernel_ms, cpu_cycles_m = get_process_metrics(handle)
    norm_out = out.strip().replace("\r\n", "\n")
    norm_err = err.strip().replace("\r\n", "\n")
    st = "ok" if proc.returncode == 0 else f"exit={proc.returncode}: {norm_err}"
    return RunSample(elapsed, norm_out, norm_err, peak_rss, retained_priv, page_faults, user_ms, kernel_ms, cpu_cycles_m, st)


def check_correctness(suite: str, output: str) -> bool:
    expected = REFERENCE_OUTPUTS.get(suite)
    if expected is None:
        return True
    return output == expected


def run_iris_mem_audit(
    cmd: List[str], priority: str = "high"
) -> Tuple[
    Optional[int],
    Optional[int],
    Optional[float],
    Optional[int],
    Optional[int],
    Optional[int],
    Optional[float],
    Optional[str],
]:
    res = run_once(
        cmd,
        timeout_s=60.0,
        extra_env={"IRIS_MEM_REPORT": "1", "IRIS_LEAK_CHECK": "1"},
        priority=priority,
    )
    if res.status != "ok":
        return None, None, None, None, None, None, None, f"mem audit failed: {res.status}"
    m = MEM_REPORT_RE.search(res.stderr)
    if not m:
        return None, None, None, None, None, None, None, "missing IRIS_MEM_REPORT line"
    allocs = int(m.group(1))
    freed = int(m.group(2))
    peak_heap_mb = int(m.group(3)) / (1024.0 * 1024.0)
    retained = int(m.group(4))
    rc_live = int(m.group(5))
    slab_pages = int(m.group(6)) if m.group(6) is not None else None
    slab_mapped_mb = (
        int(m.group(7)) / (1024.0 * 1024.0) if m.group(7) is not None else None
    )
    return allocs, freed, peak_heap_mb, retained, rc_live, slab_pages, slab_mapped_mb, None


def make_error_entry(
    suite: str,
    group: str,
    lang: str,
    build_ms: float,
    warmups: int,
    samples_ms: List[float],
    peak_rss_mb: float,
    retained_priv_mb: float,
    status: str,
    output: str,
) -> BenchEntry:
    return BenchEntry(
        suite=suite,
        group=group,
        lang=lang,
        build_ms=build_ms,
        warmups=warmups,
        samples_n=len(samples_ms),
        median_ms=0.0,
        p95_ms=None,
        p99_ms=None,
        min_ms=0.0,
        max_ms=0.0,
        iqr_ms=0.0,
        stddev_ms=0.0,
        cv_pct=0.0,
        percentiles_valid=False,
        variance_warning=None,
        samples_ms=samples_ms,
        ratio_vs_c=0.0,
        user_ms=None,
        kernel_ms=None,
        cpu_cycles_m=None,
        page_faults=None,
        ratio_user_vs_c=None,
        ratio_cycles_vs_c=None,
        stability_note=None,
        peak_rss_mb=peak_rss_mb,
        retained_priv_mb=retained_priv_mb,
        iris_total_allocs=None,
        iris_total_freed=None,
        iris_peak_heap_mb=None,
        iris_retained_bytes=None,
        iris_rc_live=None,
        iris_slab_pages=None,
        iris_slab_mapped_mb=None,
        status=status,
        output=output,
    )


def run_suite_langs(
    suite: str,
    group: str,
    suite_dir: Path,
    phase_langs: List[str],
    precompiled: Dict[str, Tuple[Optional[List[str]], float, Optional[str]]],
    args: argparse.Namespace,
    iris_bin: str,
    clang_bin: str,
    c_medians: Dict[str, float],
    c_user_medians: Dict[str, float],
    c_cycles_medians: Dict[str, float],
    suite_results: Dict[str, BenchEntry],
    telemetry: PdhTelemetry,
) -> bool:
    """Warm up, sample randomized round-robin, record telemetry, verify, and audit."""
    if not phase_langs:
        return False

    wait_for_thermal_ceiling(telemetry, args.max_start_temp_c, args.max_cooldown_s)

    any_failure = False
    compiled: Dict[str, Tuple[List[str], float]] = {}
    warmups_done: Dict[str, int] = {}
    target_samples: Dict[str, int] = {}
    lang_errors: Dict[str, BenchEntry] = {}
    sample_times: Dict[str, List[float]] = {}
    sample_rss: Dict[str, List[float]] = {}
    sample_priv: Dict[str, List[float]] = {}
    sample_faults: Dict[str, List[int]] = {}
    sample_user: Dict[str, List[float]] = {}
    sample_kernel: Dict[str, List[float]] = {}
    sample_cycles: Dict[str, List[float]] = {}
    sample_temps: Dict[str, List[float]] = {}
    sample_clocks: Dict[str, List[float]] = {}
    sample_ctx_s: Dict[str, List[float]] = {}
    first_out: Dict[str, str] = {}

    for lang in phase_langs:
        if lang in precompiled:
            cmd, build_ms, comp_err = precompiled[lang]
        else:
            cmd, build_ms, comp_err = compile_lang(suite, suite_dir, lang, iris_bin, clang_bin)

        if comp_err or not cmd:
            print(f"  {lang:<7} BUILD ERROR: {comp_err}")
            any_failure = True
            lang_errors[lang] = make_error_entry(
                suite, group, lang, build_ms, 0, [], 0.0, 0.0, f"build_err: {comp_err}", ""
            )
            continue

        lang_warmups = args.python_warmups if lang == "Python" else args.warmups
        lang_samples = args.python_samples if lang == "Python" else args.samples
        lang_prio = args.python_priority if lang == "Python" else args.priority

        # Explicit warm-ups (not included in timed statistics).
        w_count = 0
        failed = False
        for w in range(max(0, lang_warmups)):
            s = run_once(cmd, timeout_s=args.timeout, priority=lang_prio)
            if s.status != "ok":
                print(f"  {lang:<7} WARMUP ERROR: {s.status}")
                any_failure = True
                lang_errors[lang] = make_error_entry(
                    suite, group, lang, build_ms, w, [], s.peak_rss_mb, s.retained_priv_mb, s.status, s.stdout
                )
                failed = True
                break
            if not check_correctness(suite, s.stdout):
                print(
                    f"  {lang:<7} CORRECTNESS MISMATCH on warmup: got {s.stdout!r}, "
                    f"expected {REFERENCE_OUTPUTS.get(suite)!r}"
                )
                any_failure = True
                lang_errors[lang] = make_error_entry(
                    suite, group, lang, build_ms, w + 1, [], s.peak_rss_mb, s.retained_priv_mb, "FAIL (mismatch)", s.stdout
                )
                failed = True
                break
            w_count += 1
            first_out[lang] = s.stdout
            if args.cooldown_ms > 0:
                time.sleep(args.cooldown_ms / 1000.0)

        if failed:
            continue

        compiled[lang] = (cmd, build_ms)
        warmups_done[lang] = w_count
        target_samples[lang] = lang_samples
        sample_times[lang] = []
        sample_rss[lang] = []
        sample_priv[lang] = []
        sample_faults[lang] = []
        sample_user[lang] = []
        sample_kernel[lang] = []
        sample_cycles[lang] = []
        sample_temps[lang] = []
        sample_clocks[lang] = []
        sample_ctx_s[lang] = []

    # Control 1 + 3: Randomized round-robin sampling with thermal telemetry & cooldown.
    rng = random.Random(args.seed + sum(ord(ch) for ch in suite))
    max_rounds = max(target_samples.values(), default=0)
    for s_idx in range(max_rounds):
        if s_idx > 0 and s_idx % 10 == 0 and telemetry.available:
            cur_t, _, _ = telemetry.sample()
            if cur_t is not None and cur_t > args.max_start_temp_c + 4.0:
                wait_for_thermal_ceiling(telemetry, args.max_start_temp_c, min(args.max_cooldown_s, 8.0))
        round_langs = list(phase_langs)
        rng.shuffle(round_langs)
        for lang in round_langs:
            if lang not in compiled or s_idx >= target_samples[lang]:
                continue
            cmd, _ = compiled[lang]
            lang_prio = args.python_priority if lang == "Python" else args.priority
            s = run_once(cmd, timeout_s=args.timeout, priority=lang_prio)
            t_c, eff_mhz, ctx_rate = telemetry.sample()
            if s.status != "ok":
                print(f"  {lang:<7} RUNTIME ERROR at sample {s_idx + 1}: {s.status}")
                any_failure = True
                lang_errors[lang] = make_error_entry(
                    suite,
                    group,
                    lang,
                    compiled[lang][1],
                    warmups_done[lang],
                    list(sample_times[lang]),
                    s.peak_rss_mb,
                    s.retained_priv_mb,
                    s.status,
                    s.stdout,
                )
                del compiled[lang]
                continue
            if not check_correctness(suite, s.stdout):
                print(
                    f"  {lang:<7} CORRECTNESS MISMATCH at sample {s_idx + 1}: got {s.stdout!r}, "
                    f"expected {REFERENCE_OUTPUTS.get(suite)!r}"
                )
                any_failure = True
                lang_errors[lang] = make_error_entry(
                    suite,
                    group,
                    lang,
                    compiled[lang][1],
                    warmups_done[lang],
                    list(sample_times[lang]),
                    s.peak_rss_mb,
                    s.retained_priv_mb,
                    "FAIL (mismatch)",
                    s.stdout,
                )
                del compiled[lang]
                continue
            if lang not in first_out:
                first_out[lang] = s.stdout
            elif s.stdout != first_out[lang]:
                print(f"  {lang:<7} NONDETERMINISTIC OUTPUT at sample {s_idx + 1}: {s.stdout!r} != {first_out[lang]!r}")
                any_failure = True
                lang_errors[lang] = make_error_entry(
                    suite,
                    group,
                    lang,
                    compiled[lang][1],
                    warmups_done[lang],
                    list(sample_times[lang]),
                    s.peak_rss_mb,
                    s.retained_priv_mb,
                    "FAIL (nondeterministic)",
                    s.stdout,
                )
                del compiled[lang]
                continue
            sample_times[lang].append(s.elapsed_s * 1000.0)
            sample_rss[lang].append(s.peak_rss_mb)
            sample_priv[lang].append(s.retained_priv_mb)
            sample_faults[lang].append(s.page_faults)
            sample_user[lang].append(s.user_ms)
            sample_kernel[lang].append(s.kernel_ms)
            sample_cycles[lang].append(s.cpu_cycles_m)
            if t_c is not None:
                sample_temps[lang].append(t_c)
            if eff_mhz is not None:
                sample_clocks[lang].append(eff_mhz)
            if ctx_rate is not None:
                sample_ctx_s[lang].append(ctx_rate)
            if args.cooldown_ms > 0:
                time.sleep(args.cooldown_ms / 1000.0)

    # Control 4: Dedicated IRIS_MEM_REPORT=1 + IRIS_LEAK_CHECK=1 diagnostic audit.
    iris_mem_info: Optional[
        Tuple[
            Optional[int],
            Optional[int],
            Optional[float],
            Optional[int],
            Optional[int],
            Optional[int],
            Optional[float],
            Optional[str],
        ]
    ] = None
    if "IRIS" in compiled:
        iris_mem_info = run_iris_mem_audit(compiled["IRIS"][0], priority=args.priority)

    for lang in phase_langs:
        if lang in lang_errors:
            suite_results[lang] = lang_errors[lang]
            continue
        raw_times = list(sample_times[lang])
        times = sorted(raw_times)
        n = len(times)
        med_ms = statistics.median(times)
        mean_ms = statistics.mean(times)
        percentiles_valid = n >= args.min_percentile_samples
        p95_ms: Optional[float] = percentile(times, 95.0) if percentiles_valid else None
        p99_ms: Optional[float] = percentile(times, 99.0) if percentiles_valid else None
        min_ms = times[0]
        max_ms = times[-1]
        iqr_ms = percentile(times, 75.0) - percentile(times, 25.0) if n >= 2 else 0.0
        std_ms = statistics.stdev(times) if n >= 2 else 0.0
        cv_pct = (std_ms / mean_ms) * 100.0 if (n >= 2 and mean_ms > 0.0) else 0.0
        variance_warning = f"high_variance (CV={cv_pct:.1f}%)" if cv_pct > 15.0 else None

        med_rss = statistics.median(sample_rss[lang]) if sample_rss[lang] else 0.0
        med_priv = statistics.median(sample_priv[lang]) if sample_priv[lang] else 0.0
        med_faults = int(statistics.median(sample_faults[lang])) if sample_faults[lang] else 0
        med_user = statistics.median(sample_user[lang]) if sample_user[lang] else 0.0
        med_kernel = statistics.median(sample_kernel[lang]) if sample_kernel[lang] else 0.0
        med_cycles = statistics.median(sample_cycles[lang]) if sample_cycles[lang] else 0.0
        med_temp = round(statistics.median(sample_temps[lang]), 2) if sample_temps[lang] else None
        max_temp = round(max(sample_temps[lang]), 2) if sample_temps[lang] else None
        med_clk = round(statistics.median(sample_clocks[lang]), 1) if sample_clocks[lang] else None
        min_clk = round(min(sample_clocks[lang]), 1) if sample_clocks[lang] else None
        med_ctx = round(statistics.median(sample_ctx_s[lang]), 1) if sample_ctx_s[lang] else None

        if lang == "C":
            c_medians[suite] = med_ms
            c_user_medians[suite] = med_user
            c_cycles_medians[suite] = med_cycles
        c_med = c_medians.get(suite)
        ratio = med_ms / c_med if (c_med and c_med > 0.0) else 1.0
        c_u = c_user_medians.get(suite)
        ratio_user = (med_user / c_u) if (c_u and c_u > 0.0 and med_user > 0.0) else None
        c_cyc = c_cycles_medians.get(suite)
        ratio_cycles = (med_cycles / c_cyc) if (c_cyc and c_cyc > 0.0 and med_cycles > 0.0) else None
        stability_note = None
        if os.name == "nt" and (med_ms < 25.0 or (med_kernel > med_user and med_ms < 100.0)):
            stability_note = (
                f"short_process (wall={med_ms:.1f}ms, user={med_user:.1f}ms, kernel={med_kernel:.1f}ms): "
                "OS process creation dominates wall CV; compare batched_median_ms & cpu_cycles_m"
            )

        i_allocs = i_freed = i_ret = i_rc = i_slab_pages = None
        i_heap = i_slab_mb = None
        status = "PASS"
        if lang == "IRIS" and iris_mem_info is not None:
            i_allocs, i_freed, i_heap, i_ret, i_rc, i_slab_pages, i_slab_mb, mem_err = iris_mem_info
            if mem_err:
                status = f"FAIL ({mem_err})"
                any_failure = True
            elif (i_ret or 0) != 0 or (i_rc or 0) != 0:
                status = f"FAIL (leak ret={i_ret} rc={i_rc})"
                any_failure = True

        entry = BenchEntry(
            suite=suite,
            group=group,
            lang=lang,
            build_ms=compiled[lang][1],
            warmups=warmups_done[lang],
            samples_n=n,
            median_ms=med_ms,
            p95_ms=p95_ms,
            p99_ms=p99_ms,
            min_ms=min_ms,
            max_ms=max_ms,
            iqr_ms=iqr_ms,
            stddev_ms=std_ms,
            cv_pct=cv_pct,
            percentiles_valid=percentiles_valid,
            variance_warning=variance_warning,
            samples_ms=raw_times,
            ratio_vs_c=ratio,
            user_ms=med_user if os.name == "nt" else None,
            kernel_ms=med_kernel if os.name == "nt" else None,
            cpu_cycles_m=med_cycles if os.name == "nt" else None,
            page_faults=med_faults if os.name == "nt" else None,
            ratio_user_vs_c=ratio_user,
            ratio_cycles_vs_c=ratio_cycles,
            stability_note=stability_note,
            peak_rss_mb=med_rss,
            retained_priv_mb=med_priv,
            iris_total_allocs=i_allocs,
            iris_total_freed=i_freed,
            iris_peak_heap_mb=i_heap,
            iris_retained_bytes=i_ret,
            iris_rc_live=i_rc,
            iris_slab_pages=i_slab_pages,
            iris_slab_mapped_mb=i_slab_mb,
            status=status,
            output=first_out[lang],
            temps_c=sample_temps[lang] or None,
            eff_clocks_mhz=sample_clocks[lang] or None,
            median_temp_c=med_temp,
            max_temp_c=max_temp,
            median_eff_clock_mhz=med_clk,
            min_eff_clock_mhz=min_clk,
            median_sys_ctx_switches_s=med_ctx,
        )
        suite_results[lang] = entry
        p95_str = f"{p95_ms:8.2f}" if p95_ms is not None else "     N/A"
        p99_str = f"{p99_ms:8.2f}" if p99_ms is not None else "     N/A"
        mem_str = f"RSS={med_rss:5.1f}M Priv={med_priv:5.1f}M"
        if lang == "IRIS" and i_allocs is not None:
            slab_str = (
                f" Slab={i_slab_mb:.2f}M({i_slab_pages}p)"
                if (i_slab_mb is not None and (i_slab_pages or 0) > 0)
                else ""
            )
            mem_str += f" HeapPeak={i_heap:5.2f}M{slab_str} Allocs={i_allocs} Ret={i_ret}B"
        temp_str = f"{med_temp:4.1f}C/{med_clk:.0f}MHz" if (med_temp is not None and med_clk is not None) else "N/A"
        var_tag = " [HIGH-VAR]" if variance_warning else ""
        print(
            f"  {lang:<7} n={n:<2} med={med_ms:8.2f} p95={p95_str} p99={p99_str} "
            f"sd={std_ms:6.2f} ms (cv={cv_pct:4.1f}%) | vs C={ratio:5.2f}x | cyc={med_cycles:6.1f}M "
            f"usr={med_user:5.1f}ms pf={med_faults:<4} {temp_str} | {mem_str} | {status}{var_tag}"
        )

    return any_failure


def run_batched_short_suite(
    suite: str,
    suite_dir: Path,
    compiled_langs: List[str],
    args: argparse.Namespace,
    iris_bin: str,
    clang_bin: str,
    suite_results: Dict[str, BenchEntry],
    telemetry: PdhTelemetry,
) -> bool:
    """Measure short workloads batched K times inside one process to isolate compute from startup."""
    k = BATCH_ITERS[suite]
    expected_batched = "\n".join([REFERENCE_OUTPUTS[suite]] * k)
    b_compiled: Dict[str, List[str]] = {}
    any_fail = False
    for lang in compiled_langs:
        cmd, _bms, err = compile_batched_lang(suite, suite_dir, lang, k, iris_bin, clang_bin)
        if err or not cmd:
            print(f"  [batch x{k}] {lang:<6} BUILD ERR: {err}")
            any_fail = True
            continue
        ok_w = True
        for _ in range(max(1, args.warmups)):
            s = run_once(cmd, timeout_s=args.timeout, priority=args.priority)
            if s.status != "ok" or s.stdout != expected_batched:
                print(f"  [batch x{k}] {lang:<6} WARMUP/OUTPUT ERR: {s.status}")
                any_fail = True
                ok_w = False
                break
        if ok_w:
            b_compiled[lang] = cmd

    wait_for_thermal_ceiling(telemetry, args.max_start_temp_c, args.max_cooldown_s)
    rng = random.Random(args.seed + 777 + sum(ord(ch) for ch in suite))
    b_wall: Dict[str, List[float]] = {l: [] for l in b_compiled}
    b_usr: Dict[str, List[float]] = {l: [] for l in b_compiled}
    b_cyc: Dict[str, List[float]] = {l: [] for l in b_compiled}

    for _ in range(args.samples):
        order = list(b_compiled.keys())
        rng.shuffle(order)
        for lang in order:
            s = run_once(b_compiled[lang], timeout_s=args.timeout, priority=args.priority)
            if s.status != "ok" or s.stdout != expected_batched:
                any_fail = True
                continue
            b_wall[lang].append((s.elapsed_s * 1000.0) / k)
            b_usr[lang].append(s.user_ms / k)
            b_cyc[lang].append(s.cpu_cycles_m / k)
            if args.cooldown_ms > 0:
                time.sleep(min(args.cooldown_ms, 50) / 1000.0)

    c_b_med = statistics.median(b_wall["C"]) if b_wall.get("C") else None
    c_b_cyc = statistics.median(b_cyc["C"]) if b_cyc.get("C") else None
    for lang in compiled_langs:
        entry = suite_results.get(lang)
        if not entry or not b_wall.get(lang):
            continue
        vals = sorted(b_wall[lang])
        med = statistics.median(vals)
        mean = statistics.mean(vals)
        std = statistics.stdev(vals) if len(vals) >= 2 else 0.0
        cv = (std / mean) * 100.0 if (len(vals) >= 2 and mean > 0.0) else 0.0
        p95 = percentile(vals, 95.0) if len(vals) >= args.min_percentile_samples else None
        cyc = statistics.median(b_cyc[lang]) if b_cyc[lang] else 0.0
        usr = statistics.median(b_usr[lang]) if b_usr[lang] else 0.0
        rw = (med / c_b_med) if (c_b_med and c_b_med > 0.0) else 1.0
        rc = (cyc / c_b_cyc) if (c_b_cyc and c_b_cyc > 0.0 and cyc > 0.0) else None
        entry.batched_iters = k
        entry.batched_median_ms = round(med, 3)
        entry.batched_p95_ms = round(p95, 3) if p95 is not None else None
        entry.batched_cv_pct = round(cv, 2)
        entry.batched_user_ms = round(usr, 3)
        entry.batched_cycles_m = round(cyc, 3)
        entry.batched_ratio_vs_c = round(rw, 3)
        entry.batched_ratio_cycles_vs_c = round(rc, 3) if rc is not None else None
        rc_s = f"{rc:.2f}x" if rc is not None else "N/A"
        print(
            f"  [batch x{k}] {lang:<6} per-iter med={med:7.2f}ms (cv={cv:4.1f}%) "
            f"vs C={rw:4.2f}x | cyc={cyc:6.2f}M (cyc vs C={rc_s})"
        )
    return any_fail


def main() -> int:
    parser = argparse.ArgumentParser(description="5-Control Cross-Language IRIS Benchmark Runner")
    parser.add_argument("--suites", nargs="*", help="Optional subset of suite names to run")
    parser.add_argument("--langs", nargs="*", default=["C", "Rust", "IRIS", "Python"], help="Languages to run")
    parser.add_argument("--iris-bin", help="Optional path to iris compiler binary (defaults to target/release/iris.exe)")
    parser.add_argument("--samples", type=int, default=30, help="Timed samples per compiled benchmark (default: 30)")
    parser.add_argument("--seed", type=int, default=42, help="Random seed for per-round implementation shuffle (default: 42)")
    parser.add_argument("--warmups", type=int, default=3, help="Warm-up runs per compiled benchmark (default: 3)")
    parser.add_argument("--python-samples", type=int, default=3, help="Uniform timed samples per Python benchmark (default: 3, rough context only)")
    parser.add_argument("--python-warmups", type=int, default=1, help="Uniform warm-up runs per Python benchmark (default: 1)")
    parser.add_argument("--min-percentile-samples", type=int, default=10, help="Minimum samples required before reporting p95/p99 (default: 10)")
    parser.add_argument("--post-compile-settle-s", type=float, default=2.0, help="Seconds to pause after pre-compiling binaries (default: 2.0)")
    parser.add_argument("--priority", choices=["high", "above_normal", "normal"], default="high", help="Compiled child process scheduling priority on Windows (default: high)")
    parser.add_argument("--python-priority", choices=["above_normal", "normal"], default="above_normal", help="Python child process scheduling priority on Windows (default: above_normal)")
    parser.add_argument("--cooldown-ms", type=int, default=100, help="Cooldown pause between timed runs in ms (default: 100)")
    parser.add_argument("--max-start-temp-c", type=float, default=85.0, help="Wait between suites if CPU temperature exceeds this Celsius threshold (default: 85.0)")
    parser.add_argument("--max-cooldown-s", type=float, default=12.0, help="Max seconds to wait for thermal cooldown between suites (default: 12.0)")
    parser.add_argument("--batch-short", dest="batch_short", action="store_true", default=True, help="Enable batched steady-state runs for short suites (default: True)")
    parser.add_argument("--no-batch-short", dest="batch_short", action="store_false", help="Disable batched steady-state runs")
    parser.add_argument("--timeout", type=float, default=300.0, help="Per-run timeout in seconds (default: 300)")
    parser.add_argument("--affinity", default="0x4", help="CPU affinity hex mask (default: 0x4, 0 disables)")
    args = parser.parse_args()

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    iris_bin = find_iris(os.path.abspath(args.iris_bin) if args.iris_bin else None)
    clang_bin = find_clang()
    hw = get_hardware_info()
    mask = parse_affinity_mask(args.affinity)
    pinned_ok, mask_desc = apply_cpu_affinity(mask)
    total_cores = int(hw["logical_cores"] or "0")
    affinity_cores, affinity_mode, scope_note = describe_affinity_scope(mask, pinned_ok, total_cores)
    pmu_info = probe_pmu_status()
    telemetry = PdhTelemetry(mask)

    selected_suites = SUITE_LIST
    if args.suites:
        wanted = set(args.suites)
        selected_suites = [s for s in SUITE_LIST if s[0] in wanted]
        if not selected_suites:
            print(f"No matching suites for {args.suites}", file=sys.stderr)
            return 2

    compiled_langs = [l for l in args.langs if l != "Python"]
    python_langs = ["Python"] if "Python" in args.langs else []

    print("=== BENCHMARK CONTROLS ===")
    print(f"Hardware  : {hw['cpu']} | cores={hw['logical_cores']} | os={hw['os']}")
    print(f"PowerPlan : {hw['power_scheme']}")
    if "High performance" not in hw["power_scheme"] and "Ultimate" not in hw["power_scheme"]:
        print("  [warn] Active Windows power plan is not High/Ultimate Performance")
    print(
        f"Scope     : single_threaded | affinity={mask_desc} (applied={pinned_ok}, "
        f"mode={affinity_mode}, logical_cores={affinity_cores})"
    )
    print(f"ScopeNote : {scope_note}")
    print(f"FP Model  : strict_ieee754_no_fma_contract (-ffp-contract=off in C, strict IEEE float in IRIS/Rust/Python)")
    print(
        f"Sampling  : compiled(warmups={args.warmups}, samples={args.samples}, seed={args.seed}, randomized_round_robin=True) | "
        f"python(warmups={args.python_warmups}, samples={args.python_samples}, rough_context_only=True)"
    )
    print(
        f"Telemetry : pdh_temp_clk={telemetry.available} (max_start={args.max_start_temp_c:.0f}C) | "
        f"pmu={pmu_info.get('pmu_status')} | batch_short={args.batch_short}"
    )
    print(
        f"Scheduling: compiled_priority={args.priority} | python_priority={args.python_priority} | cooldown={args.cooldown_ms} ms | "
        f"post_compile_settle={args.post_compile_settle_s:.1f}s | timeout={args.timeout:.0f}s | "
        "interleaved round-robin | thermal_phase_isolation=True"
    )
    print(f"Toolchains: IRIS={iris_bin}")
    print(f"            Clang={clang_bin} | Rustc={shutil.which('rustc') or 'rustc'} | Python={sys.version.split()[0]}")

    results: Dict[str, Dict[str, BenchEntry]] = {s: {} for s, _, _ in selected_suites}
    c_medians: Dict[str, float] = {}
    c_user_medians: Dict[str, float] = {}
    c_cycles_medians: Dict[str, float] = {}
    any_failure = False

    precompiled: Dict[str, Dict[str, Tuple[Optional[List[str]], float, Optional[str]]]] = {
        s: {} for s, _, _ in selected_suites
    }
    if compiled_langs:
        print("\n--- Phase 0: Pre-compile All Native Binaries + Settle ---")
        compiled_count = 0
        for suite, _group, suite_dir in selected_suites:
            for lang in langs_of(suite_dir, compiled_langs):
                cmd, build_ms, comp_err = compile_lang(suite, suite_dir, lang, iris_bin, clang_bin)
                precompiled[suite][lang] = (cmd, build_ms, comp_err)
                if not comp_err:
                    compiled_count += 1
        print(f"  Compiled {compiled_count} native targets.")
        if compiled_count > 0 and args.post_compile_settle_s > 0.0:
            print(f"  Settling {args.post_compile_settle_s:.1f}s before timed runs...")
            time.sleep(args.post_compile_settle_s)

        print("\n--- Phase 1: Compiled Languages (C / Rust / IRIS randomized round-robin) ---")
        for suite, group, suite_dir in selected_suites:
            print(f"\n[{group.upper()} / {suite}]")
            if run_suite_langs(
                suite,
                group,
                suite_dir,
                langs_of(suite_dir, compiled_langs),
                precompiled[suite],
                args,
                iris_bin,
                clang_bin,
                c_medians,
                c_user_medians,
                c_cycles_medians,
                results[suite],
                telemetry,
            ):
                any_failure = True
            if args.batch_short and suite in BATCH_ITERS:
                if run_batched_short_suite(
                    suite,
                    suite_dir,
                    compiled_langs,
                    args,
                    iris_bin,
                    clang_bin,
                    results[suite],
                    telemetry,
                ):
                    any_failure = True

    if python_langs:
        print("\n--- Phase 2: Interpreted Reference (Python — rough context only, not statistically equivalent) ---")
        for suite, group, suite_dir in selected_suites:
            print(f"\n[{group.upper()} / {suite} (Python)]")
            if run_suite_langs(
                suite,
                group,
                suite_dir,
                python_langs,
                {},
                args,
                iris_bin,
                clang_bin,
                c_medians,
                c_user_medians,
                c_cycles_medians,
                results[suite],
                telemetry,
            ):
                any_failure = True
    telemetry.close()

    # Control 5b: cross-language output agreement check across all passing entries per suite.
    print("\n--- Cross-Language Correctness Agreement ---")
    for suite, _group, _dir in selected_suites:
        passing_outputs = {
            lang: entry.output
            for lang, entry in results[suite].items()
            if entry.status == "PASS"
        }
        unique_outputs = set(passing_outputs.values())
        if len(unique_outputs) > 1:
            any_failure = True
            print(f"  {suite:<15}: DISAGREEMENT -> {passing_outputs}")
            for lang, entry in results[suite].items():
                if entry.status == "PASS":
                    entry.status = "FAIL (cross-lang mismatch)"
        elif len(passing_outputs) > 0:
            canon = REFERENCE_OUTPUTS.get(suite, next(iter(unique_outputs)))
            print(f"  {suite:<15}: AGREE ({', '.join(passing_outputs.keys())}) == {canon.replace(chr(10), ' / ')}")

    for suite, _, _ in selected_suites:
        results[suite] = {l: results[suite][l] for l in args.langs if l in results[suite]}

    out_json = OUT_DIR / "results.json"
    payload = {
        "hardware": hw,
        "controls": {
            "workload_concurrency": "single_threaded",
            "affinity_mask": mask_desc,
            "affinity_applied": pinned_ok,
            "affinity_logical_cores": affinity_cores,
            "affinity_mode": affinity_mode,
            "scope_note": scope_note,
            "fp_semantics": "strict_ieee754_no_fma_contract",
            "compiled_priority": args.priority,
            "python_priority": args.python_priority,
            "post_compile_settle_s": args.post_compile_settle_s,
            "compiled_warmups": args.warmups,
            "compiled_samples": args.samples,
            "sampling_schedule": "randomized_round_robin",
            "random_seed": args.seed,
            "batch_short_enabled": args.batch_short,
            "batch_short_iters": BATCH_ITERS,
            "python_warmups": args.python_warmups,
            "python_samples": args.python_samples,
            "python_statistical_tier": "rough_context_only",
            "min_percentile_samples": args.min_percentile_samples,
            "cooldown_ms": args.cooldown_ms,
            "max_start_temp_c": args.max_start_temp_c,
            "telemetry_available": telemetry.available,
            "pmu_probe": pmu_info,
            "timeout_s": args.timeout,
            "thermal_phase_isolation": True,
        },
        "suites": {s: {l: asdict(e) for l, e in entries.items()} for s, entries in results.items()},
    }
    out_json.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    print(f"\nSaved JSON report to {out_json}")
    if len(selected_suites) == len(SUITE_LIST) and len(args.langs) == 4:
        version = subprocess.run([iris_bin, "--version"], capture_output=True, text=True).stdout
        write_page(payload, " ".join(version.split()[:2]).replace("iris", "IRIS"))

    py_hdr = f"Python med (n={args.python_samples})"
    print("\n=== SUMMARY TABLE (single-logical-core pinned | median ms | p95 | vs C | IRIS Heap & Retained) ===")
    print(
        f"{'Benchmark':<15} | {'C med(p95)':>14} | {'Rust med(p95)':>15} | "
        f"{'IRIS med/p95 (vs C)':>23} | {py_hdr:>16} | {'IRIS Allocs / PeakH / Ret':>26}"
    )
    print("-" * 123)
    for suite, _group, _dir in selected_suites:
        row = results[suite]
        c_e = row.get("C")
        r_e = row.get("Rust")
        i_e = row.get("IRIS")
        p_e = row.get("Python")

        def fmt_p95(entry: Optional[BenchEntry], width: int = 5) -> str:
            if not entry or entry.p95_ms is None:
                return f"{'N/A':>{width}}"
            return f"{entry.p95_ms:{width}.1f}"

        c_s = f"{c_e.median_ms:7.1f}({fmt_p95(c_e, 5)})" if c_e and c_e.status == "PASS" else "           ERR"
        r_s = f"{r_e.median_ms:7.1f}({fmt_p95(r_e, 5)})" if r_e and r_e.status == "PASS" else "            ERR"
        if i_e and i_e.status == "PASS":
            i_s = f"{i_e.median_ms:7.1f}/{fmt_p95(i_e, 6)} ({i_e.ratio_vs_c:4.2f}x)"
            alloc_k = f"{i_e.iris_total_allocs}" if (i_e.iris_total_allocs or 0) < 10000 else f"{(i_e.iris_total_allocs or 0)/1000:.1f}k"
            h_s = f"{alloc_k:>7} / {i_e.iris_peak_heap_mb or 0:5.2f}M / {i_e.iris_retained_bytes or 0}B"
        else:
            i_s = f"ERR ({i_e.status if i_e else 'missing'})"
            h_s = "N/A"
        p_s = f"{p_e.median_ms:16.1f}" if p_e and p_e.status == "PASS" else f"{(p_e.status if p_e else 'ERR'):>16}"
        print(f"{suite:<15} | {c_s} | {r_s} | {i_s:>23} | {p_s} | {h_s:>26}")

    print(
        f"\nScope & Statistics Note: {scope_note}\n"
        f"Tail percentiles (p95/p99) require n >= {args.min_percentile_samples}; "
        f"Python uses uniform n={args.python_samples} with suppressed percentiles (N/A) and must not be compared directly to native p95/p99."
    )

    return 1 if any_failure else 0


if __name__ == "__main__":
    raise SystemExit(main())
