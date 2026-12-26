"""Run the host CLI on both backends. Optionally inspect six cross-target objects."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import struct
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = ROOT / "tests/fixtures/portable_runtime.iris"
OUT = ROOT / "target/portability"
ARCHES = ("x86_64", "aarch64")
TARGETS = ("unknown-linux-gnu", "apple-darwin", "pc-windows-msvc")


def verify_memory(stderr):
    reports = [line for line in stderr.splitlines() if line.startswith("IRIS_MEM_REPORT:")]
    if not reports:
        raise RuntimeError(f"native fixture produced no allocator report\n{stderr}")
    for report in reports:
        counts = {key: int(n) for key, n in re.findall(r"(\w+)=(-?\d+)\b", report)}
        if (counts.get("total_allocs", 0) <= 0
                or counts["total_allocs"] != counts.get("total_freed")
                or counts.get("retained_bytes") != 0 or counts.get("rc_live") != 0):
            raise RuntimeError(f"unbalanced native allocation report: {report}")


def verify_object(obj, arch, target):
    data = obj.read_bytes()
    index = ARCHES.index(arch)
    if target == "apple-darwin":
        valid = struct.unpack_from("<II", data) == (0xFEEDFACF, (0x01000007, 0x0100000C)[index])
    elif target == "unknown-linux-gnu":
        valid = (data[:6] == b"\x7fELF\x02\x01"
                 and struct.unpack_from("<HH", data, 16) == (1, (62, 183)[index]))
    else:
        valid = struct.unpack_from("<H", data)[0] == (0x8664, 0xAA64)[index]
    if not valid:
        raise RuntimeError(f"wrong object format or architecture for {obj}")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("compiler", type=Path)
    cli.add_argument("--objects", action="store_true")
    cli.add_argument("--report", type=Path, help="write a new, path-free JSON report on success")
    opts = cli.parse_args()
    if opts.report and opts.report.exists():
        cli.error("choose a new report path to preserve previous evidence")
    compiler = opts.compiler.resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.pop("IRIS_FORCE_INTERP", None)

    def run(cmd, **extra):
        output = subprocess.run(cmd, env={**env, **extra}, cwd=OUT, capture_output=True,
                                encoding="utf-8", timeout=180)
        if output.returncode:
            raise RuntimeError(f"{cmd} failed ({output.returncode})\n{output.stdout}\n{output.stderr}")
        return output

    def verify(result, label):
        if "IRIS_PORTABLE_OK" not in result.stdout.splitlines():
            raise RuntimeError(f"{label} missing marker: {result}")
        print(label, "passed", flush=True)

    if opts.report:
        version = run([compiler, "--version"]).stdout
        target = re.search(r"^Target:\s+(\S+)", version, re.MULTILINE)
        if not target or not version.startswith("iris "):
            raise RuntimeError("missing IRIS version or target")
        evidence = {
            "version": version.splitlines()[0],
            "compiler_target": target[1],
            "compiler_sha256": hashlib.sha256(compiler.read_bytes()).hexdigest(),
            "fixture_sha256": hashlib.sha256(FIXTURE.read_bytes()).hexdigest(),
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
        }
    verify(run([compiler, "--emit", "eval", FIXTURE], IRIS_FORCE_INTERP="1"), "interpreter")
    binary = OUT / ("smoke.exe" if sys.platform == "win32" else "smoke")
    binary.unlink(missing_ok=True)
    run([compiler, "build", FIXTURE, "-o", binary])
    native = run([binary], IRIS_LEAK_CHECK="1", IRIS_MEM_REPORT="1")
    verify_memory(native.stderr)
    verify(native, "native")
    print(native.stderr.strip())
    objects = []
    if opts.objects:
        for target in TARGETS:
            for arch in ARCHES:
                triple = f"{arch}-{target}"
                ir = OUT / f"{triple}.ll"
                obj = ir.with_suffix(".o")
                ir.unlink(missing_ok=True)
                obj.unlink(missing_ok=True)
                run([compiler, "--target", triple, "--emit", "llvm", "-o", ir, FIXTURE])
                if f'target triple = "{triple}"' not in ir.read_text(encoding="utf8"):
                    raise RuntimeError(f"unexpected target triple in {ir}")
                run([env.get("IRIS_CLANG", "clang"), f"--target={triple}", "-O2", "-c", ir, "-o", obj])
                verify_object(obj, arch, target)
                print(triple, "object passed", flush=True)
                objects.append(triple)
    if opts.report:
        evidence.update(
            completed_utc=datetime.now(timezone.utc).isoformat(),
            interpreter="passed", native="passed", cross_objects=objects,
            allocator_reports=[dict(re.findall(r"(\w+)=(-?\d+)\b", line))
                               for line in native.stderr.splitlines() if line.startswith("IRIS_MEM_REPORT:")],
        )
        with opts.report.open("x", encoding="utf-8") as stream:
            json.dump(evidence, stream, indent=2)
            stream.write("\n")


if __name__ == "__main__":
    main()
