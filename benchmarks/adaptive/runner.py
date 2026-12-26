#!/usr/bin/env python3
"""Runs the adaptive benchmarks and writes down what they printed.

Each experiment is an IRIS program that checks itself and prints lines such as
`RESULT spring archive found=10 of=10`. This script builds and runs them, sends
the repaired controller through the gates of `iris evolve`, and writes
results.json and the results in README.md. It contains no results of its own.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
EXPERIMENTS = {
    "damaged_plant": "01_damaged_plant/plant.iris",
    "conserved_quantities": "02_symbolic_discovery/discover.iris",
    "changing_conditions": "03_nonstationary_generalization/queue.iris",
}


def find_iris(given):
    name = "iris.exe" if os.name == "nt" else "iris"
    path = Path(given) if given else ROOT / "target" / "release" / name
    if not path.exists():
        sys.exit(f"no compiler at {path}: build it with `cargo build --release` or pass --iris")
    return path.resolve()


def run(command, **more):
    done = subprocess.run([str(c) for c in command], capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=600, **more)
    if done.returncode:
        sys.exit(f"{' '.join(map(str, command))} failed ({done.returncode}):\n{done.stdout}{done.stderr}")
    return done.stdout + done.stderr


def number(text):
    try:
        return int(text)
    except ValueError:
        try:
            return float(text)
        except ValueError:
            return text


def read_results(output):
    """`RESULT a b x=1 y=2` becomes {"a b": {"x": 1, "y": 2}}."""
    found = {}
    for line in output.splitlines():
        if line.startswith("RESULT "):
            head, _, formula = line[7:].partition(" formula=")
            words = head.split()
            values = dict(w.split("=", 1) for w in words if "=" in w)
            row = {k: number(v) for k, v in values.items()}
            if formula:
                row["formula"] = formula
            found[" ".join(w for w in words if "=" not in w)] = row
    if not found:
        sys.exit(f"the program printed no results:\n{output}")
    return found


def gates(iris, work):
    """The repaired controller goes through `iris evolve`; the log says what passed."""
    where = HERE / "01_damaged_plant"
    rules = where / "constitution.txt"
    log = work / "audit.jsonl"
    run([iris, "evolve", "--baseline", where / "baseline.iris", "--candidate", where / "candidate.iris",
         "--cases", where / "cases.json", "--constitution", rules,
         "--constitution-sha256", hashlib.sha256(rules.read_bytes()).hexdigest(),
         "--audit", log, "--audit-head", work / "head.json", "--min-output=-1000", "--max-output=1000"])
    events = [json.loads(line)["event"] for line in log.read_text(encoding="utf-8").splitlines()]
    return [e["gate"] for e in events if e["kind"] == "gate_passed"]


def play(iris, work, source):
    program = work / (Path(source).stem + (".exe" if os.name == "nt" else ""))
    run([iris, "build", HERE / source, "-o", program])
    return run([program])


def table(head, rows):
    lines = ["| " + " | ".join(head) + " |", "|" + "|".join([" --- "] + [" ---: "] * (len(head) - 1)) + "|"]
    return "\n".join(lines + ["| " + " | ".join(str(c) for c in row) + " |" for row in rows])


def report(r):
    plant, laws, queue = (r["results"][k] for k in EXPERIMENTS)
    cases = [("Pulls the wrong way", "reversed"), ("Wrong way at half strength", "reversed_half"),
             ("Right way at 30% strength", "weak"), ("Stays healthy", "healthy")]
    rows = []
    for text, key in cases:
        fixed, adapting = plant[f"{key} fixed"], plant[f"{key} adapting"]
        rows.append([text, f"{fixed['held']} of {fixed['trials']}", f"{adapting['held']} of {adapting['trials']}",
                     f"{adapting['noticed_ms']} ms" if adapting["noticed_ms"] else "-", f"{adapting['worst']:.3f} rad"])
    out = [f"Measured on {r['date']} with IRIS {r['iris']} ({r['processor']}, {r['system']}).", "",
           "**1. Damaged plant**: how often the weight stayed up.", "",
           table(["What the motor does", "Fixed controller", "Adapting controller", "Fault noticed after (median)",
                  "Largest angle when adapting"], rows), "",
           f"The repaired policy also passed {len(r['gates'])} of 7 gates of `iris evolve`: "
           + ", ".join(f"`{g}`" for g in r["gates"]) + ".", "",
           "**2. Conserved quantities**: runs that found a formula which also stays constant on orbits the search never saw.", ""]
    rows = []
    for text, key in [("Weight on a spring", "spring"), ("Planet around a star", "planet")]:
        for way, name in [("archive", "archive"), ("luck", "plain luck")]:
            x = laws[f"{key} {way}"]
            rows.append([text, name, f"{x['found']} of {x['of']}", f"{x['tries']:,}" if x["found"] else "-",
                         f"`{x['formula']}`" if x["found"] else "-"])
    out += [table(["System", "Search", "Found", "Formulas tried (median)", "First formula found"], rows), "",
            "**3. Changing conditions**: windows needed to settle on a good batch size.", ""]
    rows = []
    for text, key in [("Never changes", "fixed"), ("Learns, no memory", "without_memory"), ("Learns and remembers", "with_memory")]:
        x = queue[key]
        rows.append([text, x["first"] if x["first"] >= 0 else "never", x["again"] if x["again"] >= 0 else "never",
                     f"{x['missed']} of {x['of']}", f"{x['share']:.1f}%"])
    out += [table(["Server", "New condition (median)", "Condition returns (median)", "Visits that never got good",
                   "Points, of the best possible"], rows)]
    return "\n".join(out)


def main():
    cli = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    cli.add_argument("--iris", help="the compiler to use (default: target/release)")
    cli.add_argument("--dry-run", action="store_true", help="print the results without writing any file")
    args = cli.parse_args()
    iris = find_iris(args.iris)
    results = {}
    with tempfile.TemporaryDirectory(prefix="iris-adaptive-") as temp:
        work = Path(temp)
        # No experiment measures time, so they can run side by side.
        with ThreadPoolExecutor() as pool:
            for name, output in zip(EXPERIMENTS, pool.map(lambda s: play(iris, work, s), EXPERIMENTS.values())):
                results[name] = read_results(output)
        passed = gates(iris, work)
    version = run([iris, "--version"]).split()[1]
    record = {
        "date": time.strftime("%Y-%m-%d"), "iris": version,
        "iris_sha256": hashlib.sha256(iris.read_bytes()).hexdigest(),
        "system": f"{platform.system()} {platform.release()}", "processor": processor(),
        "gates": passed, "results": results,
    }
    text = report(record)
    print("\n" + text)
    if args.dry_run:
        return
    (HERE / "results.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8", newline="\n")
    page = HERE / "README.md"
    old = page.read_text(encoding="utf-8")
    new, count = re.subn(r"(<!-- results -->\n).*?(<!-- end of results -->)",
                         lambda m: m.group(1) + "\n" + text + "\n\n" + m.group(2), old, flags=re.S)
    if count != 1:
        sys.exit("README.md has no place for the results")
    page.write_text(new, encoding="utf-8", newline="\n")


def processor():
    if os.name == "nt":
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    return platform.processor() or platform.machine()


if __name__ == "__main__":
    main()
