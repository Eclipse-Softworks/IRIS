"""Collect measured IRIS totals. Never substitute a zero for a failed run."""
import argparse
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import subprocess


def mean_ms(output):
    text = re.sub(r"\x1b\[[0-9;]*m", "", output)
    rows = [line.split() for line in text.splitlines() if line.split()[:1] == ["Total"]]
    if len(rows) != 1 or len(rows[0]) != 6:
        raise ValueError("expected one Total row with five timing columns")
    match = re.fullmatch(r"(\d+(?:\.\d+)?)(s|ms|us|\u00b5s)", rows[0][2])
    if not match:
        raise ValueError(f"invalid mean {rows[0][2]}")
    value = float(match[1]) * {"s": 1000, "ms": 1, "us": 0.001, "\u00b5s": 0.001}[match[2]]
    if not math.isfinite(value) or value <= 0:
        raise ValueError(f"invalid mean {rows[0][2]}")
    return value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("compiler", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--iterations", type=int, default=20)
    parser.add_argument("--source", type=Path, action="append")
    args = parser.parse_args()
    if args.iterations < 1:
        parser.error("iterations must be positive")
    sources = args.source or sorted(Path("benches").glob("*.iris"))
    if not sources:
        raise SystemExit("No benchmarks found in benches/")
    results = []
    for source in sources:
        print(f"Running {source}", flush=True)
        run = subprocess.run([args.compiler.resolve(), "bench", source, "-n", str(args.iterations)],
                             stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, encoding="utf-8", timeout=600)
        print(run.stdout, flush=True)
        run.check_returncode()
        results.append({"name": source.stem, "mean_ms": mean_ms(run.stdout)})
    report = {"timestamp": datetime.now(timezone.utc).isoformat(),
              "commit": os.environ.get("GITHUB_SHA", "local"), "benchmarks": results}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
