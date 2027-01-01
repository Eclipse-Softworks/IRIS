"""Run the compiled IRIS soak and preserve progress even if the process fails."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import time


def evaluate(stdout, code, duration, elapsed):
    samples = []
    for line in stdout.splitlines():
        match = re.fullmatch(r"soak_ms=(\d+), iterations=(\d+)", line)
        if match:
            samples.append({"ms": int(match[1]), "iterations": int(match[2])})
    error = None
    if code:
        error = f"exit code {code}"
    elif not stdout.rstrip().endswith("runtime soak: ok"):
        error = "missing completion marker"
    elif elapsed + 100 < duration:
        error = "ended before requested duration"
    elif duration >= 1000 and not samples:
        error = "no progress reported"
    elif any(a["ms"] >= b["ms"] or a["iterations"] >= b["iterations"]
             for a, b in zip([{"ms": 0, "iterations": 0}] + samples, samples)):
        error = "elapsed time or iteration count did not increase"
    return dict(requested_ms=duration, elapsed_ms=elapsed, exit_code=code,
                samples=samples, error=error, passed=error is None)


def soak_clock_ns():
    # Match iris_clock_us in src/runtime/iris_runtime.c. On macOS Python's
    # monotonic clock and CLOCK_MONOTONIC can advance at different rates.
    if os.name == "posix":
        return time.clock_gettime_ns(time.CLOCK_MONOTONIC)
    return time.monotonic_ns()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--duration", type=int, default=os.environ.get("SOAK_DURATION", "15000"))
    args = parser.parse_args()
    if not 1 <= args.duration <= 7200000:
        parser.error("duration must be 1 to 7200000 ms")
    folder = args.output
    folder.mkdir(parents=True, exist_ok=True)
    env = dict(os.environ, IRIS_SOAK_DURATION_MS=str(args.duration),
               IRIS_SOAK_WIDTH="256", IRIS_SOAK_REPORT_MS=str(min(300000, max(1, args.duration//4))))
    log = folder/"runtime-soak.log"
    stderr = folder/"runtime-soak.stderr.log"
    start = soak_clock_ns()
    with log.open("wb") as out, stderr.open("wb") as err:
        try:
            result = subprocess.run([str(args.binary.resolve())], env=env, stdin=subprocess.DEVNULL,
                                    stdout=out, stderr=err, timeout=args.duration/1000 + 60)
            code = result.returncode
        except subprocess.TimeoutExpired:
            code = 124
            err.write(b"Runtime soak timed out\n")
        except OSError as exc:
            code = 127
            err.write(str(exc).encode())
    elapsed = round((soak_clock_ns() - start) / 1_000_000)
    stdout = log.read_text(encoding="utf8", errors="replace")
    print(stdout)
    report = evaluate(stdout, code, args.duration, elapsed)
    report.update(commit=os.environ.get("GITHUB_SHA"), runner=os.environ.get("RUNNER_OS", os.name),
                  arch=os.environ.get("RUNNER_ARCH"), width=256)
    (folder/"runtime-soak.json").write_text(json.dumps(report, indent=2)+"\n", encoding="utf8")
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf8") as out:
            print("### Runtime soak", file=out)
            print(f"Requested {args.duration:,} ms. Elapsed {elapsed:,} ms. "
                  f"Result {report['error'] or 'passed'}.\n", file=out)
            print("| Elapsed ms | Completed iterations |\n|---:|---:|", file=out)
            for sample in report["samples"]:
                print(f"| {sample['ms']:,} | {sample['iterations']:,} |", file=out)
    if not report["passed"]:
        raise SystemExit(report["error"])


if __name__ == "__main__":
    main()
