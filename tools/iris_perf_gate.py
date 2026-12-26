#!/usr/bin/env python3
"""Performance gate: run benchmarks, record medians, compare to baselines."""
import argparse
import json
import os
import math
import subprocess
import sys
import statistics
from pathlib import Path

# Use the same Total row, ANSI handling and units as the CI comparison.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / ".github" / "scripts"))
from collect_benchmarks import mean_ms


def bench_once(iris, benchfile):
    run = subprocess.run(
        [str(iris), "bench", benchfile], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL, encoding="utf-8", timeout=600,
    )
    try:
        log = Path("target_verify") / (Path(benchfile).stem + ".bench.log")
        log.parent.mkdir(parents=True, exist_ok=True)
        log.write_text(run.stdout, encoding="utf-8")
    except OSError as exc:
        print(f"Could not save benchmark log: {exc}", file=sys.stderr)
    try:
        return run.returncode, mean_ms(run.stdout)
    except ValueError as exc:
        print(exc, file=sys.stderr)
        return run.returncode, None


def main():
    p = argparse.ArgumentParser()
    p.add_argument('bench', help='bench .iris file to run')
    p.add_argument('--iris', default=os.environ.get('IRIS_BIN','target\\debug\\iris.exe'))
    p.add_argument('--runs', type=int, default=5)
    p.add_argument('--baseline', default='engineering/v1/bench_baselines.json')
    p.add_argument('--threshold-pct', type=float, default=10.0, help='allowed percent regression')
    p.add_argument('--allow-record', action='store_true', help='allow recording a missing baseline')
    args = p.parse_args()

    if args.runs < 1 or not math.isfinite(args.threshold_pct) or args.threshold_pct < 0:
        p.error("runs must be positive and threshold must be finite and nonnegative")
    iris = Path(args.iris).resolve()
    if not iris.exists():
        print(f"iris binary not found at {iris}")
        sys.exit(2)

    samples = []
    for i in range(args.runs):
        rc, val = bench_once(iris, args.bench)
        if rc != 0 or val is None:
            print(f"bench run {i} failed or returned no numeric value")
            sys.exit(3)
        samples.append(val)
        print(f"run {i}: {val}")

    median = statistics.median(samples)
    print(f"median: {median}")

    basefile = Path(args.baseline)
    baselines = {}
    if basefile.exists():
        baselines = json.loads(basefile.read_text())

    key = args.bench
    if key not in baselines:
        if args.allow_record:
            print(f"No baseline for {key}; recording {median}")
            baselines[key] = median
            basefile.parent.mkdir(parents=True, exist_ok=True)
            basefile.write_text(json.dumps(baselines, indent=2))
            print("Baseline saved. Rerun to enforce gate.")
            sys.exit(0)
        else:
            print(f"ERROR: no baseline for {key}; run with --allow-record to create one")
            sys.exit(2)

    baseline = baselines[key]
    if type(baseline) not in (int, float) or not math.isfinite(baseline) or baseline <= 0:
        p.error(f"invalid baseline for {key}")
    # regression means median slower (larger) than baseline
    pct = (median - baseline) / baseline * 100.0
    print(f"baseline={baseline} median={median} change={pct:.2f}%")
    if pct > args.threshold_pct:
        print(f"PERF REGRESSION: {pct:.2f}% > {args.threshold_pct}%")
        sys.exit(1)
    else:
        print("Performance within threshold")
        # update baseline if faster
        if median < baseline:
            baselines[key] = median
            basefile.write_text(json.dumps(baselines, indent=2))
            print("Baseline updated to faster value")
        sys.exit(0)

if __name__ == '__main__':
    main()
