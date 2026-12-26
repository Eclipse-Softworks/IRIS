"""Compare native programs built by two IRIS compilers on the same host.

Build each source once per compiler. Check output before timing, then alternate
launch order. Elapsed runtime includes process startup. Single build timings
are descriptive only. The CI compile-and-evaluate comparison remains separate.
"""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def measure(command, cwd, env):
    start = time.perf_counter_ns()
    result = subprocess.run(command, cwd=cwd, env=env, capture_output=True, timeout=180)
    ms = (time.perf_counter_ns() - start) / 1_000_000
    if result.returncode:
        raise RuntimeError(f"{command} failed ({result.returncode}): "
                           f"{result.stderr.decode(errors='replace')[-1200:]}")
    return ms, result.stdout


def compare(source, compilers, work, samples, env):
    paths = [work / (f"bench-{source.stem}-{i}" + (".exe" if os.name == "nt" else ""))
             for i in range(2)]
    build_ms = []
    for compiler, path in zip(compilers, paths):
        duration, _ = measure([compiler, "--no-cache", "build", source, "-o", path], work, env)
        build_ms.append(duration)
    # Warm up both images. Neither warmup counts as a sample.
    _, expected = measure([paths[0]], work, env)
    if measure([paths[1]], work, env)[1] != expected:
        raise ValueError(f"{source.name} output differs between builds")
    timings = [[], []]
    for n in range(samples):
        for i in ((0, 1) if n % 2 == 0 else (1, 0)):
            duration, stdout = measure([paths[i]], work, env)
            if stdout != expected:
                raise ValueError(f"{source.name} output changed during measurement")
            timings[i].append(duration)
    before, after = map(statistics.median, timings)
    return {"name": source.stem, "build_ms": build_ms, "runtime_ms": timings,
            "median_ms": [before, after], "change_pct": 100 * (after / before - 1)}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("previous", type=Path)
    cli.add_argument("candidate", type=Path)
    cli.add_argument("report", type=Path)
    cli.add_argument("--samples", type=int, default=10)
    cli.add_argument("--threshold-pct", type=float, default=50)
    cli.add_argument("--source", type=Path, action="append")
    args = cli.parse_args()
    if args.samples < 2 or args.samples % 2:
        cli.error("choose a positive even sample count to balance launch order")
    if not math.isfinite(args.threshold_pct) or args.threshold_pct < 0:
        cli.error("threshold must be finite and nonnegative")
    sources = args.source or sorted((Path(__file__).resolve().parents[1] / "benches").glob("*.iris"))
    if not sources or len({p.stem for p in sources}) != len(sources):
        cli.error("expected benchmarks with distinct names")
    compilers = [args.previous.resolve(strict=True), args.candidate.resolve(strict=True)]
    hashes = [hashlib.sha256(p.read_bytes()).hexdigest() for p in compilers]
    env = os.environ.copy()
    env.pop("IRIS_FORCE_INTERP", None)
    rows = []
    with tempfile.TemporaryDirectory(prefix="iris-bench-") as temp:
        for source in sources:
            row = compare(source.resolve(), compilers, Path(temp), args.samples, env)
            rows.append(row)
            a, b = row["median_ms"]
            print(f"{source.stem:30s} {a:8.2f} -> {b:8.2f} ms {row['change_pct']:+.1f}%", flush=True)
    if hashes != [hashlib.sha256(p.read_bytes()).hexdigest() for p in compilers]:
        raise RuntimeError("compiler changed during measurement")
    report = {"order": ["previous", "candidate"], "compiler_sha256": hashes,
              "samples": args.samples, "threshold_pct": args.threshold_pct, "benchmarks": rows}
    args.report.parent.mkdir(parents=True, exist_ok=True)
    args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    return int(any(row["change_pct"] > args.threshold_pct for row in rows))


if __name__ == "__main__":
    raise SystemExit(main())
