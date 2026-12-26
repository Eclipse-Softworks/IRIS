"""Build the native runtime, measure short lists and repeat, and soak workers in one process."""
import argparse
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "target" / "runtime-checks"
WINDOWS = sys.platform == "win32"


def build(name, fixture, runtime):
    exe = OUT / (name + (".exe" if WINDOWS else ""))
    cmd = [os.getenv("CC", "clang"), "-O2", "-Isrc/runtime", "-Isrc/runtime/vendor",
           "-Wno-deprecated-declarations", f"tests/fixtures/runtime_{fixture}.c",
           str(runtime), "src/runtime/tf_shim.c", "src/runtime/onnx_shim.c", "-o", str(exe)]
    if WINDOWS:
        cmd += ["-D_CRT_SECURE_NO_WARNINGS", "-lws2_32", "-lbcrypt", "-ladvapi32",
                "-lshell32", "-luser32", "-lcrypt32", "-ldbghelp", "-lole32", "-lwinhttp"]
    else:
        cmd += ["-pthread", "-lm", "-ldl"]
    subprocess.run(cmd, check=True, cwd=ROOT)
    return exe


def run(exe, args, log, timeout):
    env = dict(os.environ, IRIS_MEM_REPORT="1", IRIS_LEAK_CHECK="1")
    start = time.monotonic()
    with (OUT / log).open("wb") as stream:
        result = subprocess.run([exe, *args], stdout=stream, stderr=subprocess.STDOUT,
                                timeout=timeout, env=env, cwd=ROOT)
    text = (OUT / log).read_text(errors="replace")
    if result.returncode or "IRIS_MEM_REPORT:" not in text:
        raise RuntimeError(f"{log} failed ({result.returncode})\n{text[-1500:]}")
    data = {k: float(v) for k, v in re.findall(r"(\w+)=([0-9.]+)", text)}
    if not (data["total_allocs"] > 0 and data["total_allocs"] == data["total_freed"]
            and data["retained_bytes"] == data["rc_live"] == 0):
        raise RuntimeError(f"unbalanced runtime in {log}: {data}")
    data["elapsed_seconds"] = time.monotonic() - start
    return data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, help="previous iris_runtime.c with compatible headers")
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--cycles", type=int, default=1000)
    parser.add_argument("--timeout", type=int, default=1800)
    opts = parser.parse_args()
    if not 1 <= opts.cycles <= 100000 or opts.samples < 1 or opts.timeout < 1:
        parser.error("cycles must be 1..100000 and samples and timeout must be positive")
    OUT.mkdir(parents=True, exist_ok=True)
    runtime = ROOT / "src/runtime/iris_runtime.c"
    soak = build("memory", "memory", runtime)
    result = run(soak, ["soak", str(opts.cycles)], "soak.log", opts.timeout)
    if result["completed_cycles"] != opts.cycles:
        raise RuntimeError("incomplete run")
    report = {"soak": result}
    print("soak", result, flush=True)
    cases = [build("current", "bench", runtime)]
    if opts.baseline:
        cases.append(build("baseline", "bench", opts.baseline.resolve()))
    for mode in ["small", "large", "repeat"]:
        samples = {exe.stem: [] for exe in cases}
        for i in range(opts.samples):
            for exe in cases[::1 if i % 2 == 0 else -1]:
                sample = run(exe, [mode], f"{exe.stem}-{mode}-{i}.log", opts.timeout)
                samples[exe.stem].append(sample)
        report[mode] = {name: {key: statistics.median(row[key] for row in rows)
                               for key in rows[0] if key.endswith("_ms") or key == "peak_heap_bytes"}
                        for name, rows in samples.items()}
        print(mode, report[mode], flush=True)
    report["samples"] = opts.samples
    (OUT / "results.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
