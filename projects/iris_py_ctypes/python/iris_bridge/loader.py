"""Platform-aware shared-library discovery, auto-build, and CDLL loading."""

from __future__ import annotations

import ctypes
import os
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Optional

_DLL_DIR_HANDLES: list[Any] = []


def shared_lib_filename(stem: str = "iris_py_ctypes") -> str:
    """Return the platform shared library filename for `stem`."""
    if sys.platform.startswith("win"):
        return f"{stem}.dll"
    if sys.platform == "darwin":
        return f"lib{stem}.dylib"
    return f"lib{stem}.so"


def project_root() -> Path:
    """Return `projects/iris_py_ctypes` root directory."""
    return Path(__file__).resolve().parents[2]


def find_iris_compiler(repo_root: Optional[Path] = None) -> Path:
    """Locate the `iris` compiler executable via env, target dirs, or PATH."""
    env_bin = os.environ.get("IRIS_BIN")
    if env_bin:
        candidate = Path(env_bin)
        if candidate.is_file():
            return candidate

    root = repo_root or project_root().parents[1]
    exe = "iris.exe" if sys.platform.startswith("win") else "iris"
    for profile in ("release", "debug"):
        candidate = root / "target" / profile / exe
        if candidate.is_file():
            return candidate

    which_bin = shutil.which("iris")
    if which_bin:
        return Path(which_bin)

    raise FileNotFoundError(
        "Could not find the `iris` compiler executable. "
        "Build it with `cargo build` or set IRIS_BIN."
    )


def build_shared_library(
    output_path: Optional[Path] = None,
    *,
    simd: bool = True,
    strict_ownership: bool = True,
) -> Path:
    """Invoke `iris build --shared` to compile `iris_core/lib.iris`."""
    proj = project_root()
    src = proj / "iris_core" / "lib.iris"
    out = output_path or (proj / "dist" / shared_lib_filename())
    out.parent.mkdir(parents=True, exist_ok=True)

    compiler = find_iris_compiler(proj.parents[1])
    cmd = [str(compiler)]
    if strict_ownership:
        cmd.append("--strict-ownership")
    if simd:
        cmd.append("--simd")
    cmd.extend(["build", "--shared", "-o", str(out), str(src)])

    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0 or not out.is_file():
        raise RuntimeError(
            f"IRIS shared build failed (exit={proc.returncode}):\n"
            f"CMD: {' '.join(cmd)}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return out


def resolve_library_path(auto_build: bool = True) -> Path:
    """Resolve existing shared library path or build it on demand."""
    env_lib = os.environ.get("IRIS_PY_CTYPES_LIB")
    if env_lib:
        p = Path(env_lib)
        if not p.is_file():
            raise FileNotFoundError(f"IRIS_PY_CTYPES_LIB does not exist: {p}")
        return p

    proj = project_root()
    candidates = [
        proj / "dist" / shared_lib_filename(),
        proj / "dist" / f"lib{shared_lib_filename()}",
    ]
    source = proj / "iris_core" / "lib.iris"
    for cand in candidates:
        if not cand.is_file():
            continue
        # A library older than its source lacks what the source has added
        # since, and was loaded all the same.
        stale = source.is_file() and source.stat().st_mtime > cand.stat().st_mtime
        if stale and auto_build:
            return build_shared_library(cand)
        return cand

    if not auto_build:
        raise FileNotFoundError(
            f"Shared library not found in {proj / 'dist'}. "
            "Run `iris --strict-ownership --simd build --shared` first."
        )
    return build_shared_library(proj / "dist" / shared_lib_filename())


def load_library(
    lib_path: Optional[Path | str] = None,
    *,
    auto_build: bool = True,
) -> tuple[ctypes.CDLL, Path]:
    """Load the IRIS shared library via `ctypes.CDLL` and return `(cdll, path)`."""
    resolved = Path(lib_path) if lib_path is not None else resolve_library_path(auto_build=auto_build)
    if hasattr(os, "add_dll_directory") and resolved.parent.is_dir():
        _DLL_DIR_HANDLES.append(os.add_dll_directory(str(resolved.parent)))
    return ctypes.CDLL(str(resolved)), resolved
