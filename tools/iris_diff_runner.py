#!/usr/bin/env python3
"""Compare successful integer-main IRIS programs using two independent backends."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def equivalent(interpreted, native):
    # eval appends main's result. Remove exactly that line and nothing from
    # the program output, even if it is itself a sequence of numbers.
    lines = interpreted.splitlines()
    return bool(lines) and lines[-1] == "0" and lines[:-1] == native.splitlines()


def run(command, env, log):
    try:
        process = subprocess.run(command, env=env, stdin=subprocess.DEVNULL,
                                 capture_output=True, timeout=90)
        code, out, err = process.returncode, process.stdout, process.stderr
    except subprocess.TimeoutExpired as e:
        code, out, err = 124, e.stdout or b"", (e.stderr or b"") + b"\ntimeout\n"
    except OSError as e:
        code, out, err = 127, b"", str(e).encode()
    log.with_suffix(".out").write_bytes(out)
    log.with_suffix(".err").write_bytes(err)
    if code:
        print(f"{log.stem} exited {code}. See {log.with_suffix('.err')}")
    return code, out.decode("utf-8")


def compare(iris, path, folder):
    folder.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.pop("IRIS_FORCE_INTERP", None)
    i, left = run([iris, "--emit", "eval", path], dict(env, IRIS_FORCE_INTERP="1"), folder/"interpreter")
    with tempfile.TemporaryDirectory() as tmp:
        binary = Path(tmp) / ("example.exe" if os.name == "nt" else "example")
        build, _ = run([iris, "build", path, "-o", binary], env, folder/"build")
        n, right = (None, "") if build else run([binary], env, folder/"native")
    success = i == build == n == 0 and equivalent(left, right)
    return dict(source=str(path), interpreter=i, build=build, native=n, passed=success)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", nargs="+", type=Path)
    parser.add_argument("--iris", type=Path, default=os.environ.get(
        "IRIS_BIN", "target/debug/iris.exe" if os.name == "nt" else "target/debug/iris"))
    parser.add_argument("--workdir", type=Path, default=Path("target_verify/parity"))
    args = parser.parse_args()
    if not args.iris.is_file():
        parser.error(f"compiler unavailable at {args.iris}")
    results = []
    for index, source in enumerate(args.files):
        result = compare(args.iris.resolve(), source, args.workdir/f"{index:03}-{source.stem}")
        print("PASS" if result["passed"] else "FAIL", source)
        results.append(result)
    (args.workdir/"results.json").write_text(json.dumps(results, indent=2)+"\n", encoding="utf8")
    return int(any(not row["passed"] for row in results))


if __name__ == "__main__":
    raise SystemExit(main())
