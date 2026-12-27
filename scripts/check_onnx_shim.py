"""Check the ONNX shim: repeated failures followed by successful inference.

Builds tests/fixtures/runtime_onnx.c against the C runtime and runs it

  1. under AddressSanitizer: every failure path, then inference (memory errors),
     and eight threads loading onnxruntime at once then sharing a session,
  2. optimized: the threads check in fresh processes, the failure check, and
     inference soaks bounded for leaks,
  3. optionally against an older onnx_shim.c (--control), which must exceed the
     leak bound, so the bound is shown to detect a leak.

A leak is judged on growth over the second half of each run, after one-time
allocator and ORT settling. On glibc the fixture reads mallinfo2, which counts
every live malloc byte in the process, onnxruntime's included. Elsewhere it
reads private memory, which is coarser, so the bound is looser.

The strict bounds apply to the failure paths and to inference on one shared
session. The shim switches onnxruntime's telemetry off by default. With it on
(IRIS_ONNX_TELEMETRY=1), onnxruntime 1.32 grows its own heap by buffering an
event for each session and each failed run that it cannot upload; that growth
is printed for information. Session churn keeps a loose bound that still
catches a gross leak.

Needs an onnxruntime shared library: --ort-lib, or on Windows the copy under
examples/04_safety. Without one it exits 77, or fails under --require.
"""
import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "onnx-shim"
WINDOWS = sys.platform == "win32"
# Growth allowed per cycle over the second half of a run, as (heap, private).
# The original shim leaked 320 heap bytes per inference on one session.
STRICT = (16, 128)
# onnxruntime 1.32 itself grew about 50 heap bytes per session created.
SESSIONS = (256, 1024)


def build(name, shim, sanitize):
    exe = OUT / (name + (".exe" if WINDOWS else ""))
    cmd = [os.getenv("CC", "clang"), "-O1" if sanitize else "-O2", "-g", "-Isrc/runtime",
           "-Isrc/runtime/vendor", "-Wno-deprecated-declarations", "tests/fixtures/runtime_onnx.c",
           "src/runtime/iris_runtime.c", "src/runtime/tf_shim.c", str(shim), "-o", str(exe)]
    if sanitize:
        cmd += ["-fsanitize=address", "-fno-omit-frame-pointer"]
    if WINDOWS:
        cmd += ["-D_CRT_SECURE_NO_WARNINGS", "-lws2_32", "-lbcrypt", "-ladvapi32", "-lshell32",
                "-luser32", "-lcrypt32", "-ldbghelp", "-lole32", "-lwinhttp", "-lpsapi"]
    else:
        cmd += ["-pthread", "-lm", "-ldl"]
        if sanitize:
            # onnxruntime throws C++ exceptions. AddressSanitizer looks up __cxa_throw when
            # the program starts, so a C program has to load the C++ library by itself.
            cmd += ["-Wl,--no-as-needed", "-lstdc++"]
    subprocess.run(cmd, check=True, cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return exe


def run(exe, mode, cycles, sanitize, telemetry=False):
    env = dict(os.environ, IRIS_MEM_REPORT="1", IRIS_LEAK_CHECK="1")
    env.pop("IRIS_ONNX_TELEMETRY", None)
    if telemetry:
        env["IRIS_ONNX_TELEMETRY"] = "1"
    if WINDOWS and sanitize:
        runtime = subprocess.check_output([os.getenv("CC", "clang"), "--print-runtime-dir"], text=True)
        env["PATH"] = runtime.strip() + os.pathsep + env["PATH"]
    if not WINDOWS:
        env["LD_LIBRARY_PATH"] = str(OUT) + os.pathsep + env.get("LD_LIBRARY_PATH", "")
        # onnxruntime keeps process-lifetime singletons; leaks are measured
        # with mallinfo2 instead of LeakSanitizer's exit report.
        env["ASAN_OPTIONS"] = "detect_leaks=0"
    log = OUT / f"{exe.stem}-{mode}-{cycles}{'-telemetry' if telemetry else ''}.log"
    with log.open("wb") as stream:
        result = subprocess.run([exe, mode, str(ROOT / "tests/fixtures"), str(OUT), str(cycles)],
                                stdout=stream, stderr=subprocess.STDOUT, env=env, cwd=OUT, timeout=3600)
    text = log.read_text(errors="replace")
    if result.returncode == 77:
        return None
    report = re.search(r"IRIS_MEM_REPORT: total_allocs=(\d+) total_freed=(\d+) .*retained_bytes=(\d+) rc_live=(\d+)", text)
    if (result.returncode or "Sanitizer" in text or "CHECK failed" in text or not report
            or report[1] != report[2] or report[3] != "0" or report[4] != "0"):
        first = max(0, min((i for i in (text.find("Sanitizer"), text.find("CHECK failed")) if i >= 0), default=0) - 200)
        shown = text[first:first + 2500] + ("\n...\n" + text[-1500:] if len(text) > first + 2500 else "")
        raise RuntimeError(f"{log.name} failed ({result.returncode})\n{shown}")
    data = {k: int(v) for k, v in re.findall(r"(\w+)=(-?\d+)", text)}
    data["ort_errors"] = text.count("iris: ORT")
    return data


def tail_rate(data, bounds):
    """Bytes per cycle over the second half, the measure used and its bound."""
    if "heap_tail_growth_bytes" in data:
        return data["heap_tail_growth_bytes"] / data["tail_cycles"], "heap", bounds[0]
    return data["private_tail_growth_bytes"] / data["tail_cycles"], "private", bounds[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ort-lib", type=Path, help="onnxruntime shared library to load")
    parser.add_argument("--require", action="store_true", help="fail instead of skipping without onnxruntime")
    parser.add_argument("--control", type=Path, help="older onnx_shim.c that must fail the leak bound")
    parser.add_argument("--asan-cycles", type=int, default=30)
    parser.add_argument("--thread-runs", type=int, default=10, help="fresh processes for the threads mode")
    parser.add_argument("--cycles", type=int, default=1000, help="check, failures and sessions")
    parser.add_argument("--soak", type=int, default=3000, help="runs, and the control")
    opts = parser.parse_args()
    lib = opts.ort_lib or (ROOT / "examples/04_safety/onnxruntime.dll" if WINDOWS else None)
    if not lib or not lib.is_file():
        print("onnxruntime library not found; pass --ort-lib", file=sys.stderr)
        return 1 if opts.require else 77
    OUT.mkdir(parents=True, exist_ok=True)
    if WINDOWS:
        shutil.copy2(lib, OUT / "onnxruntime.dll")
        shared = lib.with_name("onnxruntime_providers_shared.dll")
        if shared.is_file():
            shutil.copy2(shared, OUT / shared.name)
    else:
        shutil.copy2(lib, OUT / "libonnxruntime.so")

    shim = ROOT / "src/runtime/onnx_shim.c"
    checked = run(build("onnx-asan", shim, True), "check", opts.asan_cycles, True)
    if checked is None:
        print("onnxruntime could not be loaded", file=sys.stderr)
        return 1 if opts.require else 77
    print(f"AddressSanitizer: {opts.asan_cycles} cycles of failures then inference passed, "
          f"{checked['ort_errors']} expected ORT errors, allocator balanced", flush=True)
    # A fresh process each time: the race is in the first load of onnxruntime.
    run(OUT / ("onnx-asan" + (".exe" if WINDOWS else "")), "threads", 50, True)
    fast = build("onnx", shim, False)
    for _ in range(opts.thread_runs):
        run(fast, "threads", 200, False)
    print(f"threads: 8 threads loaded onnxruntime together and ran 1600 shared-session inferences, "
          f"{opts.thread_runs + 1} processes passed (one under AddressSanitizer)", flush=True)

    failed = []
    plan = (("check", opts.cycles, None), ("failures", opts.cycles, STRICT),
            ("runs", opts.soak, STRICT), ("sessions", opts.cycles, SESSIONS))
    for mode, cycles, bounds in plan:
        data = run(fast, mode, cycles, False)
        if bounds is None:
            print(f"{mode}: {cycles} cycles passed, {data['ort_errors']} expected ORT errors", flush=True)
            continue
        rate, measure, bound = tail_rate(data, bounds)
        verdict = "passed" if rate <= bound else "FAILED"
        print(f"{mode}: {cycles} cycles {verdict}, {measure} growth {rate:.1f} B/cycle over the "
              f"last {data['tail_cycles']} (bound {bound})", flush=True)
        if rate > bound:
            failed.append(mode)
    data = run(fast, "failures", opts.cycles, False, telemetry=True)
    rate, measure, _ = tail_rate(data, STRICT)
    print(f"failures with IRIS_ONNX_TELEMETRY=1: {measure} growth {rate:.1f} B/cycle (not bounded)",
          flush=True)

    if opts.control:
        data = run(build("onnx-control", opts.control.resolve(), False), "runs", opts.soak, False)
        rate, measure, bound = tail_rate(data, STRICT)
        print(f"control: {opts.control.name} {measure} growth {rate:.1f} B/cycle "
              f"({'detected' if rate > bound else 'NOT detected'})", flush=True)
        if rate <= bound:
            failed.append("control")
    if failed:
        print("failed: " + ", ".join(failed), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
