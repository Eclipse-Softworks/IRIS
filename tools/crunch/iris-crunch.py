#!/usr/bin/env python3
"""Runs the simulations of this folder and its neighbours, one or all, and shows how long each took."""

import argparse
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

TOOLS = Path(__file__).resolve().parents[1]
PROGRAMS = {
    "galaxy": ("crunch/galaxy_sim.iris", "Two galaxies of 300 bodies pass each other"),
    "wind_tunnel": ("crunch/wind_tunnel.iris", "Air flows around a cylinder"),
    "three_body": ("crunch/three_body.iris", "Three stars attract each other"),
    "epidemic": ("human_problems/epidemic_monte_carlo.iris", "An epidemic under many policies"),
    "alignment": ("human_problems/genomic_alignment.iris", "Compare short sequences with a long one"),
    "language_model": ("neural_dialogue/train_lm.iris", "Train a small language model"),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("program", nargs="?", default="all", choices=[*PROGRAMS, "all"])
    parser.add_argument("--iris", default=os.environ.get("IRIS_BIN") or shutil.which("iris") or "iris")
    options = parser.parse_args()
    iris = os.path.abspath(options.iris) if os.path.exists(options.iris) else options.iris
    failed = 0
    for name in PROGRAMS if options.program == "all" else [options.program]:
        path, what = PROGRAMS[name]
        print(f"== {name}: {what}", flush=True)
        start = time.perf_counter()
        code = subprocess.run([iris, "run", str(TOOLS / path)]).returncode
        failed += code != 0
        print(f"== {name}: {time.perf_counter() - start:.2f} s, exit code {code}\n", flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
