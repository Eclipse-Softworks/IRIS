#!/usr/bin/env python3
"""Compares IRIS with the C programs of the Benchmarks Game, at its sizes.

The C programs use the website's flags. See README.md for local safety checks. Every program
first has to print the official output for the small official input, and at full size what
the others print. Then they run in random order, their output thrown away as on the website.
The time is that of the whole process.

Writes results.json and the tables in README.md.
"""

import argparse
import ctypes
import datetime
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
THREADS = os.cpu_count() or 1
NEAR = 4  # C programs for each task that are timed many times
MOST_RUNS = 60
# Name, what it does, the size of the website, and the size of its sample output. A size
# in quotes is that of a file made by `fasta`, given on standard input.
TASKS = {
    "fannkuchredux": ("Flip the numbers of every permutation", 12, 7),
    "nbody": ("Move the sun and four planets", 50_000_000, 1000),
    "spectralnorm": ("Largest singular value of a matrix", 5500, 100),
    "mandelbrot": ("Picture of the Mandelbrot set", 16_000, 200),
    "fasta": ("Write long DNA sequences", 25_000_000, 1000),
    "knucleotide": ("Count pieces of DNA in a hash table", "25000000", "1000"),
    "revcomp": ("Write the other strand of DNA, backwards", "100000000", "1000"),
    "regexredux": ("Search and replace with patterns", "5000000", "1000"),
    "pidigits": ("Digits of pi with large whole numbers", 10_000, 30),
    "binarytrees": ("Build and count very many trees", 21, 10),
}
# Flags of the website beyond the common ones, and what a program needs here.
EXTRA = {"mandelbrot-gcc-6": ["-mno-fma", "-fno-finite-math-only", "-DLONG_IS_64"]}
LIBRARIES = {"pidigits": ["-lgmp"], "regexredux": ["-lpcre2-8"], "binarytrees-gcc-2": ["-lapr-1"]}
# On the website this one gets as many threads as the computer had: 4.
ARGUMENTS = {"fannkuchredux-gcc-6": ["-t", str(THREADS)]}


class Counters(ctypes.Structure):
    _fields_ = [("size", ctypes.c_uint32), ("faults", ctypes.c_uint32)] + [
        (name, ctypes.c_size_t) for name in ("peak", "now", "a", "b", "c", "d", "file", "peak_file")]


def run_once(command, source):
    """Seconds, processor seconds and largest memory of one run."""
    given = open(source, "rb") if source else subprocess.DEVNULL
    before = time.perf_counter()
    process = subprocess.Popen(command, stdin=given, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    error = process.communicate()[1]
    seconds = time.perf_counter() - before
    if source:
        given.close()
    if process.returncode:
        raise RuntimeError(f"{command[0]} ended with {process.returncode}: {error[-300:]}")
    kernel = ctypes.windll.kernel32
    handle = ctypes.c_void_p(int(process._handle))
    times = [ctypes.c_ulonglong() for _ in range(4)]
    kernel.GetProcessTimes(handle, *map(ctypes.byref, times))
    memory = Counters(size=ctypes.sizeof(Counters))
    kernel.K32GetProcessMemoryInfo(handle, ctypes.byref(memory), memory.size)
    return seconds, (times[2].value + times[3].value) / 1e7, memory.peak / 1e6


def output_of(command, source):
    with open(source or os.devnull, "rb") as given:
        # The program has a handle of its own from here on.
        process = subprocess.Popen(command, stdin=given, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    digest, start = hashlib.sha256(), b""
    while part := process.stdout.read(1 << 20):
        # IRIS ends its lines the way of Windows when it prints text.
        part = part if "mandelbrot" in command[0] else part.replace(b"\r\n", b"\n")
        start += part if len(start) < 20_000 else b""
        digest.update(part)
    if process.wait():
        raise RuntimeError(f"{command[0]} ended with {process.returncode}")
    return digest.hexdigest(), start


def build(options, folder, tasks):
    """The programs of each task: a name and a command without the size."""
    libraries = [flag for path in options.lib for flag in (f"-L{path}",)]
    headers = [f"-I{HERE / 'c'}"] + [f"-I{path}" for path in options.include]
    programs, left_out = {}, []
    for task in tasks:
        exe = folder / f"{task}-iris.exe"
        subprocess.run([str(options.iris), "build", str(HERE / "iris" / f"{task}.iris"), "-o", str(exe)],
                       check=True, capture_output=True)
        programs[task] = {"IRIS": [str(exe)]}
        for source in sorted((HERE / "c").glob(f"{task}-gcc-*.c")):
            name = source.stem
            exe = folder / f"{name}.exe"
            wanted = LIBRARIES.get(name, LIBRARIES.get(task, []))
            done = subprocess.run(
                [options.gcc, "-pipe", "-O3", "-fomit-frame-pointer", "-march=native", *EXTRA.get(name, []),
                 "-fopenmp", "-pthread", "-D_GNU_SOURCE", *headers, "-include", "on_windows.h", str(source),
                 "-o", str(exe), *libraries, *wanted, "-lm"], capture_output=True, text=True, errors="replace")
            if done.returncode:
                reason = re.search(r"error: (.*)|cannot find (.*)", done.stderr)
                left_out.append(f"{name}: {reason.group(0) if reason else 'does not build'}")
            else:
                programs[task][f"C #{name.rsplit('-', 1)[1]}"] = [str(exe)]
    return programs, left_out


def command_for(command, size):
    name = Path(command[0]).stem
    return [*command, *ARGUMENTS.get(name, []), "0" if isinstance(size, str) else str(size)]


def check(task, programs, small, full, files):
    """Leaves out programs that do not print what they should."""
    wanted = next((HERE / "expected").glob(f"{task}.*")).read_bytes()
    problems, groups, seconds = [], {}, {}
    for name, command in list(programs.items()):
        try:
            start = output_of(command_for(command, small), files.get(small))[1]
            # The website allows the last digit of a picture's points to differ.
            differ = sum(a != b for a, b in zip(start, wanted)) + abs(len(start) - len(wanted))
            if differ > (1 if task == "mandelbrot" else 0):
                raise RuntimeError("the sample output differs")
        except (RuntimeError, OSError) as error:
            problems.append(f"{task} {name}: {error}")
            del programs[name]
    if "IRIS" not in programs:
        sys.exit("\n".join(problems))
    for name, command in programs.items():
        before = time.perf_counter()
        digest = output_of(command_for(command, full), files.get(full))[0]
        seconds[name] = time.perf_counter() - before
        groups.setdefault(digest, []).append(name)
    if task != "mandelbrot":
        ours = next(names for names in groups.values() if "IRIS" in names)
        if len(ours) < 2:
            sys.exit(f"{task}: nobody agrees with IRIS at full size: {groups}")
        for names in groups.values():
            if names is not ours:
                problems += [f"{task} {name}: prints something else at full size" for name in names]
                for name in names:
                    del programs[name]
    return problems, seconds


def measure(task, programs, seconds, full, files, runs):
    source = files.get(full)
    # The fastest take turns after a run that does not count. The others ran once, for the
    # check above, where reading their output takes some time, too.
    ranked = sorted((name for name in programs if name != "IRIS"), key=seconds.get)
    near = ["IRIS", *ranked[:NEAR]]
    # Short times vary most, so all programs of a short task run more often.
    runs = max(runs, min(MOST_RUNS, int(4 / seconds[ranked[0]])))
    found = {name: [(seconds[name], 0.0, 0.0)] for name in ranked[NEAR:]}
    found |= {name: [] for name in near}
    for turn in range(runs + 1):
        for name in random.sample(near, len(near)):
            result = run_once(command_for(programs[name], full), source)
            if turn:
                found[name].append(result)
    out = {}
    for name, times in found.items():
        out[name] = {"seconds": statistics.median(t[0] for t in times), "best": min(t[0] for t in times),
                     "worst": max(t[0] for t in times), "cpu": statistics.median(t[1] for t in times),
                     "memory_mb": max(t[2] for t in times), "runs": len(times)}
    return out


def write_page(report):
    lines = ["| Program | Size | IRIS | Fastest C | | Of its time | Processor time, IRIS / C | Memory, IRIS / C |",
             "|---|--:|--:|--:|---|--:|--:|--:|"]
    won = 0
    for task, entry in report["tasks"].items():
        ours = entry["programs"]["IRIS"]
        name, c = min(((n, p) for n, p in entry["programs"].items() if n != "IRIS"), key=lambda x: x[1]["seconds"])
        share = ours["seconds"] / c["seconds"]
        won += share < 1
        mark = f"**{ours['seconds']:.3f} s**" if share < 1 else f"{ours['seconds']:.3f} s"
        lines.append(f"| `{task}` {TASKS[task][0].lower()} | {int(entry['size']):,} | {mark} | {c['seconds']:.3f} s | "
                     f"{name[2:]} | {share:.0%} | {ours['cpu']:.1f} / {c['cpu']:.1f} s | "
                     f"{ours['memory_mb']:.0f} / {c['memory_mb']:.0f} MB |")
    head = (f"IRIS is faster than the fastest C program in {won} of {len(report['tasks'])}. Medians of "
            f"{report['runs']} runs or more on {report['date']}: {report['cpu']}, {report['threads']} threads, "
            f"{report['system']}, {report['iris']}, {report['gcc']}.")
    lines = [head, "", *lines, "", "<details><summary>Every C program</summary>", "",
             "| Program | " + " | ".join(["IRIS", "C, the number is that of the website"]) + " |", "|---|--:|---|"]
    for task, entry in report["tasks"].items():
        others = sorted(((p["seconds"], n[2:]) for n, p in entry["programs"].items() if n != "IRIS"))
        lines.append(f"| `{task}` | {entry['programs']['IRIS']['seconds']:.3f} s | "
                     + ", ".join(f"{n} {s:.2f} s" for s, n in others) + " |")
    lines += ["", "Left out: " + "; ".join(report["left_out"]) + "." if report["left_out"] else "", "", "</details>"]
    page = HERE / "README.md"
    raw = page.read_bytes()
    ending = "\r\n" if b"\r\n" in raw else "\n"
    text = raw.decode("utf-8").replace("\r\n", "\n")
    text = re.sub(r"(<!-- results -->\n).*(<!-- end of results -->)",
                  lambda m: m.group(1) + "\n".join(lines) + "\n" + m.group(2), text, flags=re.S)
    page.write_bytes(text.replace("\n", ending).encode("utf-8"))


def keep_others(report):
    """Adds the tasks that did not run from the last report. False if that one does not fit."""
    if len(report["tasks"]) == len(TASKS):
        return True
    path = HERE / "results.json"
    last = json.loads(path.read_text(encoding="utf-8")) if path.exists() else {}
    others = [key for key in report if key not in ("tasks", "left_out")]
    if any(last.get(key) != report[key] for key in others) or len(last["tasks"]) != len(TASKS):
        print("nothing written: the other results are of another day, computer, compiler or number of runs")
        return False
    left = [line for line in last["left_out"] if line.split("-")[0].split(":")[0] not in report["tasks"]]
    report["left_out"] = list(dict.fromkeys(left + report["left_out"]))
    report["tasks"] = {task: report["tasks"].get(task) or last["tasks"][task] for task in TASKS}
    return True


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--iris", type=Path, default=ROOT / "target/release/iris.exe")
    parser.add_argument("--gcc", default=shutil.which("gcc", path=r"C:\msys64\ucrt64\bin") or shutil.which("gcc"))
    parser.add_argument("--runs", type=int, default=9)
    parser.add_argument("--tasks", nargs="*", default=list(TASKS), choices=list(TASKS), help="measure these again only")
    parser.add_argument("--lib", action="append", default=[], help="another folder with libraries for C")
    parser.add_argument("--include", action="append", default=[], help="another folder with headers for C")
    parser.add_argument("--work", type=Path, help="where to build and keep the DNA files (2 GB)")
    parser.add_argument("--dry-run", action="store_true", help="print the results, and change no file")
    options = parser.parse_args()
    if os.name != "nt" or not options.gcc:
        sys.exit("this needs Windows and the gcc of MSYS2 (UCRT64)")
    folder = options.work or Path(tempfile.mkdtemp(prefix="iris_game_"))
    folder.mkdir(parents=True, exist_ok=True)
    for path in [*options.lib, str(Path(options.gcc).parent)]:
        os.environ["PATH"] = f"{path};{Path(path).parent / 'bin'};" + os.environ["PATH"]
    report = {"date": str(datetime.date.today()), "runs": options.runs, "threads": THREADS,
              "system": f"Windows {platform.version()}",
              "cpu": subprocess.run(["powershell", "-NoProfile", "-Command", "(Get-CimInstance Win32_Processor).Name"],
                                    capture_output=True, text=True).stdout.strip(),
              "iris": subprocess.run([str(options.iris), "--version"], capture_output=True, text=True).stdout.split(" (")[0].strip(),
              "gcc": "gcc " + subprocess.run([options.gcc, "-dumpfullversion"], capture_output=True, text=True).stdout.strip(),
              "tasks": {}}
    programs, report["left_out"] = build(options, folder, dict.fromkeys(["fasta", *options.tasks]))
    files = {}
    for task in options.tasks:
        for size in TASKS[task][1:]:
            if isinstance(size, str) and size not in files:
                files[size] = folder / f"dna-{size}.txt"
                if not files[size].exists():
                    text = subprocess.run([*programs["fasta"]["IRIS"], size], capture_output=True, check=True).stdout
                    files[size].write_bytes(text.replace(b"\r\n", b"\n"))
    for task in options.tasks:
        full, small = TASKS[task][1:]
        problems, seconds = check(task, programs[task], small, full, files)
        report["left_out"] += problems
        found = measure(task, programs[task], seconds, full, files, options.runs)
        report["tasks"][task] = {"size": full, "programs": found}
        print(task, " ".join(f"{name} {p['seconds']:.3f}" for name, p in
                             sorted(found.items(), key=lambda x: x[1]["seconds"])), flush=True)
    for line in report["left_out"]:
        print("left out:", line)
    if not options.dry_run and keep_others(report):
        (HERE / "results.json").write_text(json.dumps(report, indent=1) + "\n", encoding="utf-8")
        write_page(report)
    if not options.work:
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main()
