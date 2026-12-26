#!/usr/bin/env python3
"""How much disk the build folders of this repository take, and how to get it back.

    python scripts/build_space.py                 show it, change nothing
    python scripts/build_space.py --clean         remove outdated copies
    python scripts/build_space.py --clean --cap 20   and any build folder that is
                                                     then still over 20 GB, whole

Cargo never deletes anything: each change of the compiler leaves the old test
programs and incremental data beside the new ones, about 9 GB for one full test
build. Once the folder had grown to 150 GB. An outdated copy is an incremental
folder or a program of which a newer one with the same name exists, unless it was
used in the last hours (--hours). Only folders that cargo marked as its own (they
hold a CACHEDIR.TAG) are looked at, and nothing outside them is touched. Do not
clean while a build runs.
"""
import argparse
import os
import re
import shutil
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GB = 2**30
# "name-0123456789abcdef.exe": the part after the name differs between copies.
COPY = re.compile(r"^(?P<name>.+)-[0-9a-z]{8,}(?P<end>\.[a-z]+)?$")


def measure(path: Path) -> tuple[int, float]:
    """Bytes in a file or folder, and when anything in it last changed."""
    if not path.is_dir():
        stat = path.stat()
        return stat.st_size, stat.st_mtime
    size, newest, todo = 0, 0.0, [str(path)]
    while todo:
        with os.scandir(todo.pop()) as entries:
            for entry in entries:
                if entry.is_dir(follow_symlinks=False):
                    todo.append(entry.path)
                else:
                    stat = entry.stat(follow_symlinks=False)
                    size += stat.st_size
                    newest = max(newest, stat.st_mtime)
    return size, newest


def build_folders() -> list[Path]:
    return sorted(p for p in ROOT.glob("target*") if (p / "CACHEDIR.TAG").is_file())


def copies(folder: Path) -> list[Path]:
    """Everything of which cargo keeps one copy for every state of the sources."""
    found: list[Path] = []
    for incremental in [*folder.glob("*/incremental"), *folder.glob("*/*/incremental")]:
        found += [p for p in incremental.iterdir() if p.is_dir()]
    for deps in [*folder.glob("*/deps"), *folder.glob("*/*/deps")]:
        found += [p for p in deps.iterdir() if p.suffix in (".exe", ".pdb", "") and p.is_file()]
    # The newer layout: build/<package>/<hash>/out/<program>-<hash>.exe
    for out in [*folder.glob("*/build/*/*/out"), *folder.glob("*/*/build/*/*/out")]:
        found += [p for p in out.iterdir() if p.suffix in (".exe", ".pdb", "") and p.is_file()]
    return found


def outdated(folder: Path, hours: float) -> list[tuple[int, Path]]:
    groups: dict[tuple[str, str, str], list[tuple[float, int, Path]]] = {}
    for path in copies(folder):
        name = COPY.match(path.name)
        if name:
            size, changed = measure(path)
            place = path.relative_to(folder).parts[0] + ("/i" if path.is_dir() else "/p")
            key = (place, name["name"], name["end"] or "")
            groups.setdefault(key, []).append((changed, size, path))
    old = []
    for group in groups.values():
        group.sort(reverse=True)
        old += [(size, path) for changed, size, path in group[1:] if time.time() - changed > hours * 3600]
    return old


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--clean", action="store_true", help="remove the outdated copies")
    parser.add_argument("--cap", type=float, help="with --clean: remove a build folder that is still over this many GB")
    parser.add_argument("--hours", type=float, default=6, help="keep copies younger than this (default 6)")
    options = parser.parse_args()
    if options.cap is not None and not options.clean:
        parser.error("--cap removes a whole folder: it needs --clean")
    folders = build_folders()
    for folder in folders:
        total = measure(folder)[0]
        old = outdated(folder, options.hours)
        gain = sum(size for size, _ in old)
        print(f"{folder.name}: {total / GB:.1f} GB, of which {gain / GB:.1f} GB in {len(old)} outdated copies")
        if not options.clean:
            continue
        for _, path in old:
            shutil.rmtree(path) if path.is_dir() else path.unlink()
        total -= gain
        if options.cap is not None and total > options.cap * GB:
            print(f"{folder.name}: still {total / GB:.1f} GB, over {options.cap:g} GB: removing it whole")
            shutil.rmtree(folder)
            total = 0
        print(f"{folder.name}: now {total / GB:.1f} GB")
    if not folders:
        print("no build folders here")
    print(f"free on this disk: {shutil.disk_usage(ROOT).free / GB:.0f} GB")
    return 0


if __name__ == "__main__":
    sys.exit(main())
