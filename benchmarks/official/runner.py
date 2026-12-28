#!/usr/bin/env python3
"""Compares small IRIS programs with the same programs in other languages.

Every program is built once and its output compared with that of the C version;
a difference stops the run. After one warm-up the programs of a suite take turns
in random order. The time is that of the whole process, start included.

Writes benchmark_results.json and the results in README.md.
"""

import argparse
import hashlib
import json
import os
import platform
import random
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EXE = ".exe" if os.name == "nt" else ""
SUITES = {
    "start": "Start and print one number",
    "fib": "Recursive Fibonacci, fib(38)",
    "collatz": "Collatz sequences up to 500,000",
    "sieve": "Sieve of Eratosthenes up to 100,000",
    "matmul": "Multiply two 256 x 256 matrices of 64-bit floats",
    "quicksort": "Sort 100,000 numbers in place",
    "record": "Change two fields of a record 3 million times",
}


def output_of(command):
    done = subprocess.run([str(c) for c in command], capture_output=True, text=True, encoding="utf-8", errors="replace")
    if done.returncode:
        sys.exit(f"{' '.join(map(str, command))} failed ({done.returncode}):\n{done.stdout}{done.stderr}")
    return done.stdout + done.stderr


def languages(iris):
    """Name, version, flags, and how to build and start a program, for each language that is installed."""
    def version(command, pattern):
        return re.search(pattern, output_of(command)).group(1)

    found = {}
    clang = shutil.which("clang")
    if not clang:
        sys.exit("clang is needed: the other languages are compared with C")
    target = ["--target=x86_64-w64-windows-gnu"] if os.name == "nt" else []
    found["C"] = (f"clang {version([clang, '--version'], r'version (\S+)')}", "-O3", "c",
                  lambda src, exe: [clang, *target, "-O3", src, "-o", exe], None)
    if rustc := shutil.which("rustc"):
        found["Rust"] = (f"rustc {version([rustc, '--version'], r'rustc (\S+)')}", "-C opt-level=3 -C codegen-units=1", "rs",
                         lambda src, exe: [rustc, "-C", "opt-level=3", "-C", "codegen-units=1", src, "-o", exe], None)
    found["IRIS"] = (f"iris {version([iris, '--version'], r'iris (\S+)')}", "iris build", "iris",
                     lambda src, exe: [iris, "--no-cache", "build", src, "-o", exe], None)
    if go := shutil.which("go"):
        found["Go"] = (version([go, "version"], r"(go\d\S*)"), "go build", "go",
                       lambda src, exe: [go, "build", "-o", exe, src], None)
    if node := shutil.which("node"):
        found["Node.js"] = (f"node {version([node, '--version'], r'(v\S+)')}", "", "js", None, lambda src: [node, src])
    found["Python"] = (f"CPython {platform.python_version()}", "", "py", None, lambda src: [sys.executable, "-I", src])
    return found


def measure(command):
    """Seconds, output and the most memory in MB (Windows only) of one run."""
    start = time.perf_counter()
    process = subprocess.Popen([str(c) for c in command], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    out, err = process.communicate()
    seconds = time.perf_counter() - start
    if process.returncode:
        sys.exit(f"{command} failed ({process.returncode}): {err.decode(errors='replace')}")
    return seconds, out.decode().split(), peak_memory(process)


def peak_memory(process):
    if os.name != "nt":
        return None
    import ctypes
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
            (name, ctypes.c_size_t) for name in ("peak", "now", "a", "b", "c", "d", "e", "f")]

    counters = Counters()
    counters.cb = ctypes.sizeof(counters)
    ok = ctypes.windll.psapi.GetProcessMemoryInfo(
        wintypes.HANDLE(int(process._handle)), ctypes.byref(counters), counters.cb)
    return counters.peak / 1048576 if ok else None


def run_suite(suite, langs, runs, work, dice):
    commands, expected = {}, None
    for name, (_, _, ext, build, start) in langs.items():
        source = HERE / "suites" / suite / f"{suite}.{ext}"
        if build:
            program = work / f"{suite}_{ext}{EXE}"
            output_of(build(source, program))
            commands[name] = [program]
        else:
            commands[name] = start(source)
        _, out, _ = measure(commands[name])  # the warm-up
        if expected is None:
            expected = out
        elif out != expected:
            sys.exit(f"{suite}: {name} printed {out}, C printed {expected}")
    times = {name: [] for name in commands}
    memory = dict.fromkeys(commands, 0.0)
    for _ in range(runs):
        order = list(commands)
        dice.shuffle(order)
        for name in order:
            seconds, out, peak = measure(commands[name])
            if out != expected:
                sys.exit(f"{suite}: {name} changed its output")
            times[name].append(round(seconds * 1000, 3))
            memory[name] = max(memory[name], peak or 0.0)
    return {name: {"median_ms": round(statistics.median(ms), 2), "ms": ms, "peak_mb": round(memory[name], 1)}
            for name, ms in times.items()}


def report(record):
    names = list(record["languages"])
    lines = [f"Measured on {record['date']} on an {record['processor']} with {record['system']}: the median of "
             f"{record['runs']} runs, in milliseconds.", "",
             "| Program | " + " | ".join(names) + " |", "| --- |" + " ---: |" * len(names)]
    for suite, text in SUITES.items():
        row = record["results"][suite]
        lines.append(f"| {text} | " + " | ".join(f"{row[n]['median_ms']:,.1f}" for n in names) + " |")
    lines += ["", "The same, compared with C. 2.0 means twice the time of C.", "",
              "| Program | " + " | ".join(names[1:]) + " |", "| --- |" + " ---: |" * (len(names) - 1)]
    for suite in SUITES:
        row = record["results"][suite]
        lines.append(f"| {suite} | " + " | ".join(
            f"{row[n]['median_ms'] / row['C']['median_ms']:.2f}" for n in names[1:]) + " |")
    lines += ["", "The most memory a program used, in MB.", "",
              "| Program | " + " | ".join(names) + " |", "| --- |" + " ---: |" * len(names)]
    for suite in SUITES:
        row = record["results"][suite]
        lines.append(f"| {suite} | " + " | ".join(f"{row[n]['peak_mb']:.1f}" for n in names) + " |")
    lines += ["", "Compilers and settings: " + "; ".join(
        f"{n}: {version}" + (f" (`{flags}`)" if flags else "") for n, (version, flags) in record["languages"].items()) + "."]
    return "\n".join(lines)


def processor():
    if os.name == "nt":
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    return platform.processor() or platform.machine()


def main():
    cli = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    cli.add_argument("--iris", help="the compiler to use (default: target/release)")
    cli.add_argument("--runs", type=int, default=15, help="timed runs of each program (default: 15)")
    cli.add_argument("--dry-run", action="store_true", help="print the results without writing any file")
    args = cli.parse_args()
    iris = Path(args.iris) if args.iris else ROOT / "target" / "release" / f"iris{EXE}"
    if not iris.exists():
        sys.exit(f"no compiler at {iris}: build it with `cargo build --release` or pass --iris")
    iris = iris.resolve()
    langs = languages(iris)
    results, dice = {}, random.Random(42)
    with tempfile.TemporaryDirectory(prefix="iris-compare-") as temp:
        for suite in SUITES:
            results[suite] = run_suite(suite, langs, args.runs, Path(temp), dice)
            print(f"{suite}: " + ", ".join(f"{n} {r['median_ms']:.1f} ms" for n, r in results[suite].items()), flush=True)
    record = {"date": time.strftime("%Y-%m-%d"), "system": f"{platform.system()} {platform.release()}",
              "processor": processor(), "runs": args.runs,
              "iris_sha256": hashlib.sha256(iris.read_bytes()).hexdigest(),
              "languages": {n: (v, f) for n, (v, f, *_) in langs.items()}, "results": results}
    text = report(record)
    print("\n" + text)
    if args.dry_run:
        return
    (HERE / "benchmark_results.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8", newline="\n")
    page = HERE / "README.md"
    new, count = re.subn(r"(<!-- results -->\n).*?(<!-- end of results -->)",
                         lambda m: m.group(1) + "\n" + text + "\n\n" + m.group(2), page.read_text(encoding="utf-8"), flags=re.S)
    if count != 1:
        sys.exit("README.md has no place for the results")
    page.write_text(new, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
