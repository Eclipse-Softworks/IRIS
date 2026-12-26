"""Package a local Windows x64 candidate from a locked release build (Python 3.11+)."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import time
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[2]
BIN = ROOT / "target/release"
LIBS = ("iris_ui_host.dll", "iris_net_tls.dll", "iris_evolution.dll", "iris_evolve_host.dll")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--toolchain", type=Path, help="prepared llvm/ and ucrt64/ tree with licenses")
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    args = parser.parse_args()
    version = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf8"))["package"]["version"]
    info = subprocess.check_output([BIN / "iris.exe", "--version"], text=True, timeout=30)
    if not info.startswith(f"iris {version} ") or "x86_64-pc-windows-msvc" not in info:
        raise SystemExit("Rebuild the Windows x64 compiler for the current manifest first.")
    files = {f"bin/{name}": BIN / name for name in ("iris.exe", *LIBS)}
    files.update({"install.ps1": ROOT / "installer/install.ps1",
                  "example.iris": ROOT / "tests/fixtures/portable_runtime.iris",
                  "LICENSE": ROOT / "LICENSE", "LLVM_VERSION": ROOT / "LLVM_VERSION"})
    variant = "lightweight"
    note = "Native builds require an installed LLVM and MinGW UCRT64 toolchain."
    if args.toolchain:
        variant = "bundled"
        note = "This local build includes LLVM and a MinGW UCRT64 sysroot."
        for path in ("llvm/bin/clang.exe", "llvm/bin/ld.lld.exe", "llvm/bin/LLVM-C.dll",
                     "ucrt64/include/stdint.h", "ucrt64/lib/libucrt.a", "licenses/LLVM-LICENSE.txt"):
            if not (args.toolchain / path).is_file():
                raise SystemExit(f"Missing toolchain component {path}")
        for path in sorted(args.toolchain.rglob("*")):
            if path.is_file():
                files["toolchain/" + path.relative_to(args.toolchain).as_posix()] = path
    args.output.mkdir(exist_ok=True, parents=True)
    archive = args.output / f"IRIS-{version}-windows-x64-{variant}.zip"
    readme = rf"""# IRIS {version} for Windows x64

This unsigned candidate is for local testing. {note}
Extract the entire ZIP. From the extracted directory in PowerShell run

    .\bin\iris.exe doctor
    .\bin\iris.exe build example.iris -o example.exe
    .\example.exe

A successful run prints IRIS_PORTABLE_OK. To install into a separate user
directory without changing PATH or your editor, run

    .\install.ps1 -InstallDir "$HOME\.iris-{version}" -NoModifyPath -NoVscode -Yes

For an existing project pinned to stats 0.1.0, change the dependency to
0.1.1, run iris pkg update stats and refresh any vendored sources.
"""
    temp = archive.with_suffix(".zip.tmp")
    with zipfile.ZipFile(temp, "w", zipfile.ZIP_DEFLATED, compresslevel=3) as z:
        for name, path in files.items():
            z.write(path, name)
        z.writestr("README.md", readme)
    with zipfile.ZipFile(temp) as z:
        bad = z.testzip()
        if bad:
            raise SystemExit(f"Damaged archive entry {bad}")
    # Windows can keep a newly verified archive open briefly. Retry only
    # the rename, leaving any previous candidate intact on failure.
    for delay in (0.2, 0.5, 1, 2, 4, 0):
        try:
            temp.replace(archive)
            break
        except PermissionError:
            if not delay:
                raise
            time.sleep(delay)
    with archive.open("rb") as f:
        digest = hashlib.file_digest(f, "sha256").hexdigest()
    archive.with_suffix(".zip.sha256").write_text(f"{digest}  {archive.name}\n", encoding="ascii")
    print(digest, archive)


if __name__ == "__main__":
    main()
