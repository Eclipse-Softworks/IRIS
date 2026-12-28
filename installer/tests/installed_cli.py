"""Exercise a local Windows bundle and two registry generations in isolated prefixes."""
import argparse
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[2]


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def check(command, cwd, marker=None, *, isolated=False, interpreter=False):
    env = os.environ.copy()
    for key in ("IRIS_REGISTRY", "IRIS_FORCE_INTERP", "IRIS_UI_HOST_LIB"):
        env.pop(key, None)
    if isolated:
        env = {key: value for key, value in env.items()
               if not key.upper().startswith(("IRIS_", "LLVM_", "MSYS", "MINGW"))}
        env["PATH"] = str(Path(os.environ["SystemRoot"]) / "System32")
    if interpreter:
        env["IRIS_FORCE_INTERP"] = "1"
    result = subprocess.run(command, cwd=cwd, env=env, capture_output=True,
                            encoding="utf-8", errors="replace", timeout=240)
    if result.returncode or (marker and marker not in result.stdout):
        raise RuntimeError(f"{command} failed\n{result.stdout}\n{result.stderr}")
    return result.stdout


def check_package_upgrade(exe, work):
    project = work / "package upgrade"
    project.mkdir()
    registry = (ROOT / "registry").as_posix()
    manifest = project / "iris.toml"
    manifest.write_text(
        f'[package]\nname = "installed_check"\nversion = "0.1.0"\n'
        f'entry = "main.iris"\nregistry = "{registry}"\n\n[dependencies]\n'
        'stats = { registry = "stats", version = "=0.1.0" }\n', encoding="utf8")
    check([exe, "pkg", "install"], project)
    lock = project / "iris.lock"
    if "stats@0.1.0" not in lock.read_text(encoding="utf8"):
        raise RuntimeError("package resolution ignored the exact pin")
    # 0.1.0 moves xs inside variance_f64. Upgrade the dependency itself
    # before compiling with universal ownership.
    manifest.write_text(manifest.read_text(encoding="utf8").replace("=0.1.0", "=0.1.1"),
                        encoding="utf8")
    check([exe, "pkg", "update", "stats"], project)
    if "stats@0.1.1" not in lock.read_text(encoding="utf8"):
        raise RuntimeError("package update did not advance stats to 0.1.1")
    (project / "main.iris").write_text(
        'bring "stats"\ndef main() -> i64 {\n'
        '    val nums = list(2, 8, 5)\n'
        '    assert(sum_i64(nums) == 15)\n'
        '    assert(max_i64(nums) == 8)\n'
        '    assert(variance_f64(list(2.0, 4.0)) == 1.0)\n'
        '    println("package passed")\n    return 0\n}\n', encoding="utf8")
    check([exe, "pkg", "run"], project, "package passed")
    check([exe, "pkg", "vendor"], project)
    before = digest(lock)
    check([exe, "pkg", "run", "--offline", "--locked"], project, "package passed")
    if before != digest(lock):
        raise RuntimeError("locked run rewrote iris.lock")
    print("stats 0.1.0 -> 0.1.1, vendor and locked offline execution passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path, help="locally built bundle containing install.ps1 and bin/iris.exe")
    parser.add_argument("--previous", type=Path, help="earlier compiler for the replacement test")
    parser.add_argument("--version", help="expected compiler version")
    parser.add_argument("--bundled", action="store_true", help="require the installed toolchain with a stripped PATH")
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8")  # the report of `iris doctor` has arrows
    sums = args.archive.with_suffix(".zip.sha256")
    if sums.exists() and sums.read_text().strip() != f"{digest(args.archive)}  {args.archive.name}":
        raise RuntimeError("archive differs from its SHA-256 sidecar")
    with tempfile.TemporaryDirectory(prefix="iris install check ") as tmp:
        work = Path(tmp)
        bundle = work / "unpacked"
        with zipfile.ZipFile(args.archive) as archive:
            archive.extractall(bundle)
        prefix = work / "local install"
        exe = prefix / "bin/iris.exe"
        if args.previous:
            exe.parent.mkdir(parents=True)
            exe.write_bytes(args.previous.read_bytes())
            check([exe, "--version"], work, "iris ")
        install = ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File",
                   bundle / "install.ps1", "-InstallDir", prefix,
                   "-NoModifyPath", "-NoVscode", "-Yes"]
        if not args.bundled:
            install.append("-Lightweight")
        check(install, work)
        if digest(exe) != digest(bundle / "bin/iris.exe"):
            raise RuntimeError("installed compiler differs from the bundle")
        for dll in (bundle / "bin").glob("iris_*.dll"):
            if digest(dll) != digest(exe.parent / dll.name):
                raise RuntimeError(f"installed companion differs from {dll.name}")
        version = check([exe, "--version"], work, "iris ", isolated=args.bundled).splitlines()[0]
        if args.version and not version.startswith(f"iris {args.version} "):
            raise RuntimeError(f"unexpected version {version}")
        print(version, flush=True)
        doctor = check([exe, "doctor"], work, isolated=args.bundled)
        if args.bundled:
            print(doctor, flush=True)
            for component in ("llvm/bin/clang.exe", "llvm/bin/ld.lld.exe", "ucrt64/include"):
                if str(prefix / "toolchain" / component).lower() not in doctor.lower():
                    raise RuntimeError(f"doctor did not select the bundled {component}")
        source = work / "sample.iris"
        source.write_bytes((ROOT / "tests/fixtures/portable_runtime.iris").read_bytes())
        check([exe, "--emit", "eval", source], work, "IRIS_PORTABLE_OK",
              isolated=args.bundled, interpreter=True)
        print("installed interpreter passed", flush=True)
        check([exe, "build", source, "-o", work / "sample.exe"], work, isolated=args.bundled)
        check([work / "sample.exe"], work, "IRIS_PORTABLE_OK", isolated=args.bundled)
        print("installed compiler, doctor and standalone execution passed", flush=True)
        check_package_upgrade(exe, work)


if __name__ == "__main__":
    main()
