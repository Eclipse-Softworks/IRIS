"""Build and smoke-test an allowlisted Windows x64 archive without any live data."""
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
from urllib.request import urlretrieve
from zipfile import ZIP_DEFLATED, ZipFile

ROOT = Path(__file__).resolve().parents[1]
FILES = (
    "README.md", "Atlas.cmd", "iris.toml", "requirements.txt",
    "core/engine.iris", "atlas.py", "native.py", "cache.py", "retention.py",
    "web/atlas.css", "web/atlas.js", "web/index.html",
    "reports/wikimedia.json", "reports/requests.csv.gz",
    "reports/holdout.json", "reports/holdout.csv.gz",
    "reports/profile.json", "reports/earlier.csv.gz", "reports/later.csv.gz",
    "reports/later.json", "reports/cold.json", "benchmark.py",
    "tests/test_atlas.py", "tests/test_operations.py", "tests/console.mjs",
    "tools/mediacounts.py", "tools/package.py", "build/atlas_v2.dll",
)


def bundle_runtime(archive):
    runtime = ROOT / "build/python-3.15.3-embed-amd64.zip"
    pillow = ROOT / "build/pillow-13.0.0-cp315-cp315-win_amd64.whl"
    if not runtime.exists():
        urlretrieve("https://www.python.org/ftp/python/3.15.3/" + runtime.name, runtime)
    if not pillow.exists():
        subprocess.run([sys.executable, "-m", "pip", "download", "--dest", str(pillow.parent),
                        "--only-binary=:all:", "--platform", "win_amd64", "--python-version", "315",
                        "--abi", "cp315", "--implementation", "cp", "--no-deps", "Pillow==13.0.0"], check=True)
    for path, digest in (
        (runtime, "7a81e95e5d28752c0a22b3eb6511738ce22749c78d58785bcd41678477b1be50"),
        (pillow, "d4737f50d23ddd11d6685faacbb9252887dde0bc7997127757247983d74399d6"),
    ):
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"unexpected distribution digest for {path.name}")
        with ZipFile(path) as source:
            for name in source.namelist():
                data = source.read(name)
                if name == "python315._pth":
                    data = b"python315.zip\r\n.\r\n..\r\n"
                archive.writestr("runtime/" + name, data)


def main():
    if sys.platform != "win32" or platform.machine().lower() not in ("amd64", "x86_64"):
        raise SystemExit("Package on Windows x64")
    dll = ROOT / "build/atlas_v2.dll"
    if not dll.exists() or dll.stat().st_mtime_ns < (ROOT / "core/engine.iris").stat().st_mtime_ns:
        raise SystemExit("Run python atlas.py build first")
    target = ROOT / "build/Atlas-Windows-x64.zip"
    with tempfile.TemporaryDirectory(dir=target.parent) as temp:
        path = Path(temp) / target.name
        with ZipFile(path, "w", compression=ZIP_DEFLATED) as archive:
            for name in FILES:
                archive.write(ROOT / name, name)
            license = ROOT / "LICENSE"
            archive.write(license if license.exists() else ROOT.parents[1] / "LICENSE", "LICENSE")
            bundle_runtime(archive)
        with ZipFile(path) as archive:
            archive.extractall(temp)
        exe = str(Path(temp) / "runtime/python.exe")
        env = dict(os.environ, IRIS_BIN="no-compiler.exe")
        subprocess.run([exe, "-m", "unittest", "discover", "-s", "tests"], cwd=temp, check=True, env=env)
        subprocess.run([exe, "atlas.py", "calibrate", "reports/earlier.csv.gz", "--until", "1785542400",
                        "-o", "retrained.json"], cwd=temp, check=True, env=env)
        if json.loads((Path(temp)/"retrained.json").read_text()) != json.loads((ROOT/"reports/profile.json").read_text()):
            raise ValueError("profile mismatch")
        for trace, report in (("requests", "wikimedia"), ("holdout", "holdout"),
                              ("later", "cold"), ("later", "later")):
            expected = json.loads((Path(temp)/f"reports/{report}.json").read_text(encoding="utf8"))
            output = Path(temp) / f"{report}.json"
            profile = ["--profile", "reports/profile.json"] if report == "later" else []
            subprocess.run([exe, "atlas.py",
                            "replay", f"reports/{trace}.csv.gz", "--until", "1797811200",
                            "--label", expected["label"], "-o", str(output), *profile],
                           cwd=temp, check=True, env=env, stdout=subprocess.DEVNULL)
            if json.loads(output.read_text(encoding="utf8")) != expected:
                raise ValueError(f"replay mismatch for {trace}")
        path.replace(target)
    print(target, target.stat().st_size, "bytes")


if __name__ == "__main__":
    main()
