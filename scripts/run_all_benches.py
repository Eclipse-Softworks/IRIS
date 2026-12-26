#!/usr/bin/env python3
"""Runs `iris bench` on every program in benches/ and prints one table of median times."""

import argparse
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PHASES = ["Parse", "Compile", "Build", "Run", "Total"]


def medians(report):
    """The median of each phase. A line is: phase, min, mean, median, max, spread."""
    found = {}
    for line in re.sub(r"\x1b\[[0-9;]*m", "", report).splitlines():
        cells = line.split()
        if len(cells) == 6 and cells[0] in PHASES:
            found[cells[0]] = cells[3]
    return found


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    default = ROOT / "target" / "release" / ("iris.exe" if os.name == "nt" else "iris")
    cli.add_argument("--iris", type=Path, default=default, help="the compiler to use (default: target/release)")
    cli.add_argument("-n", "--runs", type=int, default=10, help="measured runs of each program (default: 10)")
    args = cli.parse_args()
    if not args.iris.exists():
        sys.exit(f"no compiler at {args.iris}: build it with `cargo build --release` or pass --iris")
    print("| Program | " + " | ".join(PHASES) + " |\n| --- |" + " ---: |" * len(PHASES), flush=True)
    for program in sorted((ROOT / "benches").glob("*_bench.iris")):
        done = subprocess.run([args.iris.resolve(), "bench", program, "-n", str(args.runs)],
                              capture_output=True, text=True, encoding="utf-8", errors="replace")
        found = medians(done.stderr + done.stdout)
        if done.returncode or len(found) != len(PHASES):
            sys.exit(f"{program.name} could not be measured:\n{done.stdout}{done.stderr}")
        print(f"| {program.stem.removesuffix('_bench')} | " + " | ".join(found[p] for p in PHASES) + " |", flush=True)


if __name__ == "__main__":
    main()
