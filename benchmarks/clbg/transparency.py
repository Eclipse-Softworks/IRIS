#!/usr/bin/env python3
"""Writes docs/optimization-transparency.md: what the compilers made of the benchmark programs.

For every benchmark in target/bench_clbg/results.json, collects:
1. Runtime metrics + Win32 hardware/OS counters (wall ms, user ms, kernel ms, CPU cycles, page faults, memory).
2. LLVM optimization remarks (loop-vectorize, missed vectorize, unroll factors, inline decisions) for C and IRIS binary IR.
3. Disassembly instruction counts (total insns, pushq, jo overflow branches, callq, AVX/SSE SIMD insns) for hot functions.
4. PE binary footprint & imported DLLs via llvm-objdump -p.
5. The allocations of the two programs that use the heap most (binary_trees, hash_map).

Outputs:
- target/bench_clbg/transparency.json
- docs/optimization-transparency.md
"""

from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import shutil
import statistics
import subprocess
import tempfile
import time
from typing import Any, Dict, List, Optional, Tuple


REPO_ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = REPO_ROOT / "target" / "bench_clbg"

SUITE_DIRS: Dict[str, Tuple[str, Path]] = {
    "fib": ("official", REPO_ROOT / "benchmarks" / "official" / "suites" / "fib"),
    "collatz": ("official", REPO_ROOT / "benchmarks" / "official" / "suites" / "collatz"),
    "sieve": ("official", REPO_ROOT / "benchmarks" / "official" / "suites" / "sieve"),
    "matmul": ("official", REPO_ROOT / "benchmarks" / "official" / "suites" / "matmul"),
    "quicksort": ("official", REPO_ROOT / "benchmarks" / "official" / "suites" / "quicksort"),
    "nbody": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "nbody"),
    "mandelbrot": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "mandelbrot"),
    "spectral_norm": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "spectral_norm"),
    "binary_trees": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "binary_trees"),
    "fannkuch_redux": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "fannkuch_redux"),
    "hash_map": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "hash_map"),
    "fasta": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "fasta"),
    "reverse_complement": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "reverse_complement"),
    "k_nucleotide": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "k_nucleotide"),
    "pidigits": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "pidigits"),
    "regex_redux": ("clbg", REPO_ROOT / "benchmarks" / "clbg" / "regex_redux"),
}

HOT_FUNCS: Dict[str, Dict[str, List[str]]] = {
    "fib": {"C": ["fib"], "Rust": ["fib"], "IRIS": ["iris.fib", "__iris_tre_fast_iris_fib"]},
    "collatz": {"C": ["main", "collatz"], "Rust": ["main", "collatz"], "IRIS": ["iris_main", "iris.collatz_length"]},
    "sieve": {"C": ["main"], "Rust": ["main"], "IRIS": ["iris_main"]},
    "matmul": {"C": ["main"], "Rust": ["main"], "IRIS": ["iris_main"]},
    "quicksort": {
        "C": ["main", "quicksort", "partition"],
        "Rust": ["main", "quicksort", "partition"],
        "IRIS": ["iris_main", "iris.quicksort", "iris.partition", "__iris_raw_quicksort", "__iris_raw_partition"],
    },
    "nbody": {"C": ["main", "advance", "energy"], "Rust": ["advance", "energy"], "IRIS": ["iris_main", "iris.advance", "iris.energy"]},
    "mandelbrot": {"C": ["main"], "Rust": ["main"], "IRIS": ["iris_main"]},
    "spectral_norm": {
        "C": ["main", "eval_A", "eval_AtA_times_u", "eval_A_times_u", "eval_At_times_u"],
        "Rust": ["eval_A", "eval_AtA_times_u", "eval_A_times_u", "eval_At_times_u"],
        "IRIS": ["iris_main", "iris.eval_A", "iris.eval_A_times_u", "iris.eval_At_times_u", "iris.eval_AtA_times_u"],
    },
    "binary_trees": {
        "C": ["make_tree", "check_tree", "free_tree"],
        "Rust": ["make_tree", "check_tree"],
        "IRIS": ["iris.make_tree", "iris.check_tree"],
    },
    "fannkuch_redux": {"C": ["main", "fannkuch"], "Rust": ["fannkuch", "main"], "IRIS": ["iris_main", "iris.fannkuch"]},
    "hash_map": {
        "C": ["main", "map_inc", "map_get_or0"],
        "Rust": ["main"],
        "IRIS": ["iris_main", "iris_map_set_str_i64", "iris_map_get_str_i64", "iris_str_concat_i64_buf"],
    },
}

SIMD_MNEMONICS = re.compile(
    r"^(v?(?:add|sub|mul|div|fmadd|fnmadd|sqrt|mov|broadcast|pbroadcast|pcmpeq|psub|padd|pxor|por|pand|cmpp)[a-z]*)\b"
)


def find_tool(name: str, preferred: Optional[str] = None) -> str:
    if preferred and Path(preferred).is_file():
        return preferred
    llvm23 = Path(r"C:\llvm-23.1.1\bin") / f"{name}.exe"
    if llvm23.is_file():
        return str(llvm23)
    return shutil.which(name) or name


def without_paths(text: str, *folders: Path) -> str:
    """The report is published: no folder of the computer that made it belongs in there."""
    for folder in (*folders, REPO_ROOT, Path(tempfile.gettempdir()), Path.home()):
        for spelling in (str(folder), folder.as_posix(), str(folder.resolve())):
            text = re.sub(re.escape(spelling) + r"[\\/]?", "", text, flags=re.I)
    return text.replace("\\", "/")


def find_iris(override: Optional[str] = None) -> str:
    if override:
        return override
    rel = REPO_ROOT / "target" / "release" / "iris.exe"
    dbg = REPO_ROOT / "target" / "debug" / "iris.exe"
    if rel.is_file():
        return str(rel)
    if dbg.is_file():
        return str(dbg)
    return shutil.which("iris") or "iris"


def collect_remarks_c(src: Path, clang_bin: str, tmp_dir: Path) -> List[str]:
    obj = tmp_dir / f"{src.stem}_c.o"
    cmd = [
        clang_bin,
        "--target=x86_64-w64-windows-gnu",
        "-O3",
        "-mavx2",
        "-mfma",
        "-ffp-contract=off",
        "-Rpass=loop-vectorize",
        "-Rpass-missed=loop-vectorize",
        "-Rpass=loop-unroll",
        "-Rpass=inline",
        "-c",
        str(src),
        "-o",
        str(obj),
    ]
    p = subprocess.run(cmd, capture_output=True, text=True)
    remarks = [without_paths(l.strip(), tmp_dir) for l in p.stderr.splitlines() if "remark:" in l]
    return remarks[:30]


def collect_remarks_and_ll_iris(
    src: Path, iris_bin: str, clang_bin: str, tmp_dir: Path
) -> Tuple[List[str], Optional[Path]]:
    out_exe = tmp_dir / f"{src.stem}_tmp.exe"
    env = os.environ.copy()
    env["IRIS_KEEP_BUILD_DIR"] = "1"
    p = subprocess.run(
        [iris_bin, "--emit", "binary", "-o", str(out_exe), str(src)],
        capture_output=True,
        text=True,
        env=env,
    )
    keep_dir: Optional[Path] = None
    for line in (p.stderr + "\n" + p.stdout).splitlines():
        m = re.search(r"keeping build dir (.+?) \(IRIS_KEEP_BUILD_DIR set\)", line)
        if m:
            keep_dir = Path(m.group(1).strip())
            break
    if not keep_dir or not keep_dir.is_dir():
        return ["(unable to locate IRIS_KEEP_BUILD_DIR)"], None
    try:
        ll_files = list(keep_dir.glob("*.ll"))
        if not ll_files:
            return ["(no .ll emitted)"], None
        saved_ll = tmp_dir / f"{src.stem}_iris_module.ll"
        shutil.copy2(ll_files[0], saved_ll)
        obj = tmp_dir / f"{src.stem}_iris_rem.o"
        cmd = [
            clang_bin,
            "--target=x86_64-w64-windows-gnu",
            "-O3",
            "-ffp-contract=off",
            "-Rpass=loop-vectorize",
            "-Rpass-missed=loop-vectorize",
            "-Rpass=loop-unroll",
            "-Rpass=inline",
            "-Rpass-missed=inline",
            "-c",
            str(saved_ll),
            "-o",
            str(obj),
        ]
        cp = subprocess.run(cmd, capture_output=True, text=True)
        return [without_paths(l.strip(), tmp_dir) for l in cp.stderr.splitlines() if "remark:" in l][:35], saved_ll
    finally:
        shutil.rmtree(keep_dir, ignore_errors=True)


def _extract_hot_asm(asm_text: str, targets: List[str]) -> Optional[str]:
    """Extract clean AT&T assembly instructions for the first matching target function for llvm-mca."""
    lines = asm_text.splitlines()
    for t in targets:
        best_block: List[str] = []
        in_fn = False
        for line in lines:
            st = line.strip()
            if not in_fn:
                st = st.split("#")[0].strip()  # `fib:   # @fib`
                m = re.match(r'^"?([A-Za-z0-9_.$@]+)"?:$', st)
                if m:
                    sym = m.group(1)
                    if sym == t or sym.endswith(f".{t}") or t in sym:
                        in_fn = True
                        best_block = []
                continue
            if st.startswith(".seh_endproc") or st.startswith(".fe_end"):
                break
            if re.match(r'^"?[A-Za-z0-9_.$@]+"?:$', st) and not st.startswith(".") and best_block:
                break
            if st.startswith(".") and not st.startswith(".L"):
                # Keep local block labels, strip DWARF/SEH directives.
                if ":" not in st or st.startswith(".seh_") or st.startswith(".cfi_"):
                    continue
            if st.startswith("#") or st.startswith("//"):
                continue
            if st.startswith(".") and ":" not in st:
                continue
            best_block.append(line)
            if len(best_block) >= 240:
                break
        if best_block:
            return "\n".join(best_block) + "\n"
    return None


def analyze_llvm_mca(
    suite: str,
    group: str,
    sdir: Path,
    iris_ll: Optional[Path],
    clang_bin: str,
    mca_bin: str,
    tmp_dir: Path,
) -> Dict[str, Any]:
    """Run llvm-mca -mcpu=skylake on compiled hot assembly for C, Rust, and IRIS."""
    out: Dict[str, Any] = {}
    asm_targets: List[Tuple[str, Path, List[str]]] = []

    c_src = sdir / f"{suite}.c"
    if c_src.is_file():
        c_s = tmp_dir / f"{suite}_c.s"
        subprocess.run(
            [
                clang_bin, "--target=x86_64-w64-windows-gnu", "-S", "-O3",
                "-mavx2", "-mfma", "-ffp-contract=off", "-fomit-frame-pointer",
                str(c_src), "-o", str(c_s),
            ],
            capture_output=True, text=True,
        )
        if c_s.is_file():
            asm_targets.append(("C", c_s, HOT_FUNCS.get(suite, {}).get("C", ["main"])))

    rs_src = sdir / f"{suite}.rs"
    if rs_src.is_file():
        rs_s = tmp_dir / f"{suite}_rust.s"
        subprocess.run(
            [
                "rustc", "-C", "opt-level=3", "-C", "target-cpu=native",
                "-C", "codegen-units=1", "--emit=asm", str(rs_src), "-o", str(rs_s),
            ],
            capture_output=True, text=True,
        )
        if rs_s.is_file():
            asm_targets.append(("Rust", rs_s, HOT_FUNCS.get(suite, {}).get("Rust", ["main"])))

    if iris_ll and iris_ll.is_file():
        ir_s = tmp_dir / f"{suite}_iris.s"
        subprocess.run(
            [
                clang_bin, "--target=x86_64-w64-windows-gnu", "-S", "-O3",
                "-ffp-contract=off", str(iris_ll), "-o", str(ir_s),
            ],
            capture_output=True, text=True,
        )
        if ir_s.is_file():
            asm_targets.append(("IRIS", ir_s, HOT_FUNCS.get(suite, {}).get("IRIS", ["iris_main"])))

    for lang, spath, tlist in asm_targets:
        snippet = _extract_hot_asm(spath.read_text(encoding="utf-8", errors="replace"), tlist)
        if not snippet:
            continue
        snip_path = tmp_dir / f"{suite}_{lang.lower()}_mca.s"
        snip_path.write_text(snippet, encoding="utf-8")
        p = subprocess.run(
            [mca_bin, "-mcpu=skylake", "-iterations=100", "-skip-unsupported-instructions=parse-failure", str(snip_path)],
            capture_output=True, text=True,
        )
        if p.returncode != 0:
            continue
        mca_out = p.stdout
        ipc_m = re.search(r"IPC:\s+([0-9.]+)", mca_out)
        uops_m = re.search(r"uOps Per Cycle:\s+([0-9.]+)", mca_out)
        rt_m = re.search(r"Block RThroughput:\s+([0-9.]+)", mca_out)
        ins_m = re.search(r"Instructions:\s+(\d+)", mca_out)
        out[lang] = {
            "skylake_ipc": float(ipc_m.group(1)) if ipc_m else None,
            "uops_per_cycle": float(uops_m.group(1)) if uops_m else None,
            "block_rthroughput": float(rt_m.group(1)) if rt_m else None,
            "mca_insns_100it": int(ins_m.group(1)) if ins_m else None,
            "spills_rsp": len(re.findall(r"\(%rsp\)", snippet)),
        }
    return out


_BB_HELPER_C = r"""
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
extern int64_t __iris_bb_counts[];
extern int64_t __iris_bb_total;
static void __iris_bb_dump(void) {
    const char *path = getenv("IRIS_BB_OUT");
    if (!path) return;
    FILE *f = fopen(path, "w");
    if (!f) return;
    for (int64_t i = 0; i < __iris_bb_total; i++) {
        if (__iris_bb_counts[i] > 0) {
            fprintf(f, "%lld %lld\n", (long long)i, (long long)__iris_bb_counts[i]);
        }
    }
    fclose(f);
}
__attribute__((constructor)) static void __iris_bb_init(void) {
    atexit(__iris_bb_dump);
}
"""


def profile_dynamic_ir(
    suite: str,
    sdir: Path,
    iris_ll: Optional[Path],
    clang_bin: str,
    tmp_dir: Path,
    runtime_c: Path,
) -> Dict[str, Any]:
    """Measure exact dynamic LLVM-IR instruction, branch, and load/store counts for C and IRIS."""
    out: Dict[str, Any] = {}
    helper_o = tmp_dir / "bb_helper.o"
    helper_c = tmp_dir / "bb_helper.c"
    if not helper_o.is_file():
        helper_c.write_text(_BB_HELPER_C, encoding="utf-8")
        subprocess.run(
            [clang_bin, "--target=x86_64-w64-windows-gnu", "-O2", "-c", str(helper_c), "-o", str(helper_o)],
            capture_output=True, text=True,
        )

    targets: List[Tuple[str, Path, bool]] = []
    c_src = sdir / f"{suite}.c"
    if c_src.is_file():
        targets.append(("C", c_src, False))
    if iris_ll and iris_ll.is_file():
        targets.append(("IRIS", iris_ll, True))

    for lang, src_path, is_iris in targets:
        opt_ll = tmp_dir / f"{suite}_{lang.lower()}_opt.ll"
        cmd_ll = [clang_bin, "--target=x86_64-w64-windows-gnu", "-S", "-emit-llvm", "-O3", "-ffp-contract=off"]
        if not is_iris:
            cmd_ll.extend(["-mavx2", "-mfma"])
        cmd_ll.extend([str(src_path), "-o", str(opt_ll)])
        if subprocess.run(cmd_ll, capture_output=True, text=True).returncode != 0 or not opt_ll.is_file():
            continue

        lines = opt_ll.read_text(encoding="utf-8", errors="replace").splitlines()
        bb_meta: List[Tuple[int, int, int, int, int]] = []  # (insns, cond_brs, loads, stores, calls)
        inst_lines: List[str] = []
        in_fn = False
        brace_depth = 0
        awaiting_first_instr = False
        cur_bb_idx = -1
        bb_ins = bb_br = bb_ld = bb_st = bb_call = 0

        def flush_bb() -> None:
            nonlocal bb_ins, bb_br, bb_ld, bb_st, bb_call
            if cur_bb_idx >= 0:
                bb_meta[cur_bb_idx] = (bb_ins, bb_br, bb_ld, bb_st, bb_call)
            bb_ins = bb_br = bb_ld = bb_st = bb_call = 0

        def emit_counter_bump(bid: int) -> List[str]:
            return [
                f"  %__bbp_{bid} = getelementptr inbounds [{{TOTAL}} x i64], ptr @__iris_bb_counts, i64 0, i64 {bid}",
                f"  %__bbv_{bid} = load i64, ptr %__bbp_{bid}, align 8",
                f"  %__bbn_{bid} = add i64 %__bbv_{bid}, 1",
                f"  store i64 %__bbn_{bid}, ptr %__bbp_{bid}, align 8",
            ]

        for line in lines:
            st = line.strip()
            if not in_fn:
                inst_lines.append(line)
                if line.startswith("define ") and line.rstrip().endswith("{"):
                    in_fn = True
                    brace_depth = 1
                    cur_bb_idx = len(bb_meta)
                    bb_meta.append((0, 0, 0, 0, 0))
                    awaiting_first_instr = True
                continue

            if st == "}":
                flush_bb()
                inst_lines.append(line)
                in_fn = False
                awaiting_first_instr = False
                cur_bb_idx = -1
                continue

            if not st or st.startswith(";"):
                inst_lines.append(line)
                continue

            # New basic block label inside function.
            if not line.startswith(" ") and not line.startswith("\t") and ":" in st and not st.startswith("!"):
                flush_bb()
                inst_lines.append(line)
                cur_bb_idx = len(bb_meta)
                bb_meta.append((0, 0, 0, 0, 0))
                awaiting_first_instr = True
                continue

            is_phi_or_lp = (" = phi " in line) or (" = landingpad " in line) or (" = catchswitch " in line) or (" = catchpad " in line) or (" = cleanuppad " in line)
            if awaiting_first_instr and not is_phi_or_lp:
                inst_lines.extend(emit_counter_bump(cur_bb_idx))
                awaiting_first_instr = False

            inst_lines.append(line)
            bb_ins += 1
            if re.match(r"^\s*br i1\b", line) or re.match(r"^\s*switch\b", line):
                bb_br += 1
            elif " = load " in line:
                bb_ld += 1
            elif re.match(r"^\s*store ", line):
                bb_st += 1
            elif "call " in line and "@llvm." not in line and "@__bb" not in line:
                bb_call += 1

        total_bbs = max(1, len(bb_meta))
        final_lines = [ln.replace("{TOTAL}", str(total_bbs)) for ln in inst_lines]
        final_lines.extend([
            "",
            f"@__iris_bb_counts = dso_local global [{total_bbs} x i64] zeroinitializer, align 16",
            f"@__iris_bb_total = dso_local constant i64 {total_bbs}, align 8",
        ])
        inst_ll = tmp_dir / f"{suite}_{lang.lower()}_inst.ll"
        inst_ll.write_text("\n".join(final_lines) + "\n", encoding="utf-8")

        prof_exe = tmp_dir / f"{suite}_{lang.lower()}_bbprof.exe"
        link_cmd = [clang_bin, "--target=x86_64-w64-windows-gnu", "-O2", str(inst_ll), str(helper_o)]
        if is_iris:
            pb_dir = REPO_ROOT / "src" / "runtime" / "prebuilt" / "x86_64-pc-windows-gnu"
            pb_objs = [pb_dir / n for n in ("iris_runtime.o", "onnx_shim.o", "tf_shim.o", "iris_ml_kernels.o")]
            if all(o.is_file() for o in pb_objs):
                link_cmd.extend([str(o) for o in pb_objs])
            else:
                link_cmd.extend(["-I", str(runtime_c.parent), "-I", str(runtime_c.parent / "vendor"),
                                 "-I", r"C:\msys64\ucrt64\include", str(runtime_c)])
        link_cmd.extend(["-Wl,--gc-sections", "-o", str(prof_exe), "-lm"])
        if is_iris:
            link_cmd.extend(["-lpthread", "-lws2_32"])
        if subprocess.run(link_cmd, capture_output=True, text=True).returncode != 0 or not prof_exe.is_file():
            continue

        bb_out_file = tmp_dir / f"{suite}_{lang.lower()}_bb.txt"
        env = os.environ.copy()
        env["IRIS_BB_OUT"] = str(bb_out_file)
        run_p = subprocess.run([str(prof_exe)], capture_output=True, text=True, env=env, timeout=120)
        if run_p.returncode != 0 or not bb_out_file.is_file():
            continue

        dyn_insns = dyn_br = dyn_loads = dyn_stores = dyn_calls = 0
        for row in bb_out_file.read_text(encoding="utf-8").splitlines():
            parts = row.split()
            if len(parts) != 2:
                continue
            bid, cnt = int(parts[0]), int(parts[1])
            if 0 <= bid < len(bb_meta):
                bi, bbr, bld, bst, bcall = bb_meta[bid]
                dyn_insns += cnt * bi
                dyn_br += cnt * bbr
                dyn_loads += cnt * bld
                dyn_stores += cnt * bst
                dyn_calls += cnt * bcall
        out[lang] = {
            "dyn_ir_insns": dyn_insns,
            "dyn_ir_branches": dyn_br,
            "dyn_ir_loads": dyn_loads,
            "dyn_ir_stores": dyn_stores,
            "dyn_ir_calls": dyn_calls,
        }
    return out


def inspect_pe(exe: Path, objdump_bin: str) -> Dict[str, Any]:
    if not exe.is_file():
        return {"exists": False}
    p = subprocess.run([objdump_bin, "-p", str(exe)], capture_output=True, text=True)
    dlls: List[str] = []
    for line in p.stdout.splitlines():
        m = re.search(r"DLL Name:\s+(\S+)", line)
        if m:
            name = m.group(1)
            if name != exe.name and name not in dlls:
                dlls.append(name)
    return {
        "exists": True,
        "size_kb": round(exe.stat().st_size / 1024.0, 1),
        "dll_imports": dlls,
    }


def analyze_disasm(exe: Path, targets: List[str], objdump_bin: str) -> Dict[str, Any]:
    if not exe.is_file():
        return {}
    p = subprocess.run([objdump_bin, "-d", "--demangle", str(exe)], capture_output=True, text=True)
    stats: Dict[str, Dict[str, int]] = {}
    cur_fn: Optional[str] = None
    for line in p.stdout.splitlines():
        m = re.match(r"^[0-9a-f]+\s+<(.+)>:$", line)
        if m:
            fn_name = m.group(1)
            matched = None
            for t in targets:
                if fn_name == t or (t in fn_name and "bench" in fn_name.lower()) or fn_name.endswith(f"::{t}"):
                    matched = fn_name
                    break
            cur_fn = matched
            if cur_fn and cur_fn not in stats:
                stats[cur_fn] = {"insns": 0, "pushq": 0, "jo": 0, "callq": 0, "simd": 0, "idiv": 0}
            continue
        if not cur_fn:
            continue
        im = re.match(r"^\s*[0-9a-f]+:\s+(?:[0-9a-f]{2}\s+)+\s*(.+)$", line)
        if not im:
            continue
        asm = im.group(1).strip()
        mnemonic = asm.split()[0] if asm else ""
        row = stats[cur_fn]
        row["insns"] += 1
        if mnemonic == "pushq":
            row["pushq"] += 1
        elif mnemonic in ("jo", "jno"):
            row["jo"] += 1
        elif mnemonic.startswith("call"):
            row["callq"] += 1
        elif mnemonic in ("idivq", "idivl"):
            row["idiv"] += 1
        if SIMD_MNEMONICS.match(mnemonic) and ("xmm" in asm or "ymm" in asm):
            row["simd"] += 1
    return stats


def write_markdown(report: Dict[str, Any], out_md: Path) -> None:
    lines: List[str] = []
    lines.append("# What the compilers made of the benchmarks\n")
    lines.append(
        f"Written on {report['date']} by `benchmarks/clbg/transparency.py` with {report['iris']}. For {len(report['suites'])} small programs in C, Rust "
        "and IRIS it shows the times, the machine code of the hot functions, what LLVM says it did, and the memory used.\n"
    )
    lines.append(
        "One computer and small programs: the order can change elsewhere. The C hash map and tree are short versions written for "
        "this comparison and call `malloc` for each entry; a tuned C library would be faster. IRIS stops on integer overflow and on an "
        "index outside a list, C does not.\n"
    )
    hw = report.get("hardware", {})
    ctrl = report.get("controls", {})
    pmu = ctrl.get("pmu_probe", {})
    lines.append(
        f"- **Hardware**: `{hw.get('cpu', 'unknown')}` | OS `{hw.get('os', 'unknown')}` | Power `{hw.get('power_scheme', 'unknown')}`"
    )
    lines.append(
        f"- **Controls**: `affinity={ctrl.get('affinity_mask')}` (`{ctrl.get('affinity_mode')}`), "
        f"`compiled n={ctrl.get('compiled_samples')}`, `schedule={ctrl.get('sampling_schedule', 'round_robin')}`, "
        f"`seed={ctrl.get('random_seed')}`, `{ctrl.get('fp_semantics')}`"
    )
    lines.append(
        f"- **Telemetry & PMU Boundary**: `PDH temp+clock={ctrl.get('telemetry_available')}` (`max_start_temp={ctrl.get('max_start_temp_c')}C`) | "
        f"`Win32 PMU={pmu.get('pmu_status', 'unknown')}` (`hw_counters={pmu.get('hw_counters_count', 0)}`). "
        "Windows gives a normal program no hardware counters. Cycles (`QueryProcessCycleTime`), temperature and clock were measured; "
        "`llvm-mca` only models a Skylake processor, and the IR counts come from a separate, instrumented build.\n"
    )

    lines.append("## Summary Matrix (Single-Shot, Batched Steady-State, Cycles, Temp/Clock & Memory)\n")
    lines.append(
        "| Suite | C med (cyc) | Rust med (cyc) | IRIS med (cyc) | IRIS/C (wall) | IRIS/C (cyc) | Batched/iter (IRIS vs C) | Temp / EffMHz | IRIS RSS / PeakHeap / Allocs / Ret |"
    )
    lines.append("|---|---|---|---|---|---|---|---|---|")

    for suite, data in report["suites"].items():
        r = data["runtime"]
        c = r.get("C", {})
        ru = r.get("Rust", {})
        ir = r.get("IRIS", {})

        def fmt_pair(e: Dict[str, Any]) -> str:
            if not e:
                return "N/A"
            med = e.get("median_ms", 0.0)
            cyc = e.get("cpu_cycles_m")
            c_s = f"{cyc:.0f}M" if cyc is not None else "-"
            return f"{med:.1f} ({c_s})"

        rc_wall = f"{ir.get('ratio_vs_c', 0):.2f}x" if ir else "N/A"
        rc_cyc = f"{ir['ratio_cycles_vs_c']:.2f}x" if ir.get("ratio_cycles_vs_c") else "N/A"
        if ir.get("batched_median_ms") is not None:
            b_cyc = f"{ir['batched_ratio_cycles_vs_c']:.2f}x cyc" if ir.get("batched_ratio_cycles_vs_c") else "-"
            batched_s = f"{ir['batched_median_ms']:.2f}ms / {ir.get('batched_ratio_vs_c', 0):.2f}x ({b_cyc})"
        else:
            batched_s = "-"
        t_c = ir.get("median_temp_c")
        clk = ir.get("median_eff_clock_mhz")
        therm_s = f"{t_c:.1f}C / {clk:.0f}" if (t_c is not None and clk is not None) else "-"
        mem = (
            f"{ir.get('peak_rss_mb', 0):.1f}M / {ir.get('iris_peak_heap_mb') or 0:.2f}M / "
            f"{ir.get('iris_total_allocs') or 0} / {ir.get('iris_retained_bytes') or 0}B"
            if ir
            else "N/A"
        )
        lines.append(
            f"| `{suite}` | {fmt_pair(c)} | {fmt_pair(ru)} | {fmt_pair(ir)} | {rc_wall} | {rc_cyc} | {batched_s} | {therm_s} | {mem} |"
        )

    lines.append("\n## Priority Pipeline (`llvm-mca -mcpu=skylake`) & Dynamic IR Profile\n")
    lines.append(
        "| Suite | MCA Skylake IPC (C / Rust / IRIS) | MCA RThroughput (C / IRIS) | Dyn IR Insns (C / IRIS) | Dyn IR Branches (C / IRIS) | IR Insns/Cycle (IRIS) |"
    )
    lines.append("|---|---|---|---|---|---|")
    for suite, sd in report["suites"].items():
        mca = sd.get("mca", {})
        dyn = sd.get("dynamic_ir", {})
        if not mca and not dyn:
            continue
        def mca_ipc(lang: str) -> str:
            v = mca.get(lang, {}).get("skylake_ipc")
            return f"{v:.2f}" if v is not None else "-"
        def mca_rt(lang: str) -> str:
            v = mca.get(lang, {}).get("block_rthroughput")
            return f"{v:.1f}" if v is not None else "-"
        def fmt_d(lang: str, key: str) -> str:
            v = dyn.get(lang, {}).get(key)
            if v is None:
                return "-"
            return f"{v / 1e6:.2f}M" if v >= 1_000_000 else f"{v:,}"
        ir_rt = sd["runtime"].get("IRIS", {})
        cyc_m = ir_rt.get("batched_cycles_m") or ir_rt.get("cpu_cycles_m")
        ir_ins = dyn.get("IRIS", {}).get("dyn_ir_insns")
        ipc_emp = f"{ir_ins / (cyc_m * 1e6):.2f}" if (ir_ins and cyc_m and cyc_m > 0) else "-"
        lines.append(
            f"| `{suite}` | {mca_ipc('C')} / {mca_ipc('Rust')} / {mca_ipc('IRIS')} | "
            f"{mca_rt('C')} / {mca_rt('IRIS')} | {fmt_d('C', 'dyn_ir_insns')} / {fmt_d('IRIS', 'dyn_ir_insns')} | "
            f"{fmt_d('C', 'dyn_ir_branches')} / {fmt_d('IRIS', 'dyn_ir_branches')} | {ipc_emp} |"
        )

    lines.append("\n## Memory of `binary_trees` and `hash_map`\n")
    for w in ("binary_trees", "hash_map"):
        if w not in report["suites"]:
            continue
        sd = report["suites"][w]
        ir = sd["runtime"].get("IRIS", {})
        lines.append(f"### `{w}` ({ir.get('ratio_vs_c', 0):.2f}x C, {ir.get('median_ms', 0):.1f} ms)")
        lines.append(
            f"- Memory: `allocs={ir.get('iris_total_allocs')}`, `peak_heap={ir.get('iris_peak_heap_mb', 0):.2f} MB`, "
            f"`slab={ir.get('iris_slab_mapped_mb', 0):.2f} MB ({ir.get('iris_slab_pages')} pages x 64 KB)`, "
            f"`retained={ir.get('iris_retained_bytes')} B`, `rc_live={ir.get('iris_rc_live')}`"
        )
        if w == "binary_trees":
            lines.append(
                f"- Variability & Thermal Telemetry: `IQR={ir.get('iqr_ms', 0):.1f} ms`, `p95={ir.get('p95_ms') or 0:.1f} ms`, "
                f"`temp med/max={ir.get('median_temp_c')}/{ir.get('max_temp_c')} C`, "
                f"`eff_clock med/min={ir.get('median_eff_clock_mhz')}/{ir.get('min_eff_clock_mhz')} MHz`"
            )
        for fn, st in sd["disasm"].get("IRIS", {}).items():
            lines.append(f"- `{fn}`: `{st['insns']}` insns, `callq={st['callq']}`, `pushq={st['pushq']}`, `jo={st['jo']}`")
        lines.append("")

    lines.append("## Per-Workload Remarks, Disassembly, MCA & PE Audit\n")
    for suite, sd in report["suites"].items():
        lines.append(f"### `{suite}` ({sd['group']})")
        ir_r = sd["runtime"].get("IRIS", {})
        if ir_r.get("stability_note"):
            lines.append(f"- **Measurement note**: {ir_r['stability_note']}")
        for lang in ("C", "Rust", "IRIS"):
            pe = sd["pe"].get(lang, {})
            if pe.get("exists"):
                lines.append(f"- **{lang} PE**: `{pe['size_kb']} KB` | DLLs: `{', '.join(pe['dll_imports'])}`")
        for lang in ("C", "Rust", "IRIS"):
            dm = sd["disasm"].get(lang, {})
            if dm:
                summary = "; ".join(
                    f"`{fn}`({st['insns']}i, push={st['pushq']}, jo={st['jo']}, call={st['callq']}, simd={st['simd']})"
                    for fn, st in dm.items()
                )
                lines.append(f"- **{lang} Hot Disasm**: {summary}")
        mca = sd.get("mca", {})
        if mca:
            mca_s = "; ".join(
                f"{l}(IPC={v.get('skylake_ipc')}, RThroughput={v.get('block_rthroughput')}, spills={v.get('spills_rsp')})"
                for l, v in mca.items()
            )
            lines.append(f"- **Skylake llvm-mca**: {mca_s}")
        for lang in ("C", "IRIS"):
            rems = sd["remarks"].get(lang, [])
            if rems:
                lines.append(f"- **{lang} LLVM Remarks** (top {min(len(rems), 8)}):")
                for rm in rems[:8]:
                    lines.append(f"  - `{rm}`")
        lines.append("")

    out_md.parent.mkdir(parents=True, exist_ok=True)
    out_md.write_text("\n".join(lines), encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate IRIS Optimization Transparency Report")
    parser.add_argument("--results", default=str(OUT_DIR / "results.json"))
    parser.add_argument("--out-json", default=str(OUT_DIR / "transparency.json"))
    parser.add_argument("--out-md", default=str(REPO_ROOT / "docs" / "optimization-transparency.md"))
    parser.add_argument("--iris-bin", help="Path to iris executable")
    args = parser.parse_args()

    results = json.loads(Path(args.results).read_text(encoding="utf-8"))
    clang_bin = find_tool("clang", r"C:\llvm-23.1.1\bin\clang.exe")
    objdump_bin = find_tool("llvm-objdump", r"C:\llvm-23.1.1\bin\llvm-objdump.exe")
    mca_bin = find_tool("llvm-mca", r"C:\llvm-23.1.1\bin\llvm-mca.exe")
    iris_bin = find_iris(os.path.abspath(args.iris_bin) if args.iris_bin else None)
    runtime_c = REPO_ROOT / "src" / "runtime" / "iris_runtime.c"
    priority_set = {"sieve", "quicksort", "fib", "fannkuch_redux", "collatz", "matmul", "spectral_norm"}

    version = subprocess.run([iris_bin, "--version"], capture_output=True, text=True).stdout.split()
    report: Dict[str, Any] = {
        "date": time.strftime("%Y-%m-%d"),
        "iris": " ".join(version[:2]),
        "hardware": results.get("hardware", {}),
        "controls": results.get("controls", {}),
        "suites": {},
    }

    with tempfile.TemporaryDirectory(prefix="iris_transp_") as td:
        tmp_dir = Path(td)
        for suite, entries in results.get("suites", {}).items():
            group, sdir = SUITE_DIRS.get(suite, ("unknown", OUT_DIR))
            remarks_c = collect_remarks_c(sdir / f"{suite}.c", clang_bin, tmp_dir) if (sdir / f"{suite}.c").is_file() else []
            remarks_iris, iris_ll = (
                collect_remarks_and_ll_iris(sdir / f"{suite}.iris", iris_bin, clang_bin, tmp_dir)
                if (sdir / f"{suite}.iris").is_file()
                else ([], None)
            )
            pe = {
                lang: inspect_pe(OUT_DIR / f"{suite}_{lang.lower()}.exe", objdump_bin)
                for lang in ("C", "Rust", "IRIS")
            }
            disasm = {
                lang: analyze_disasm(
                    OUT_DIR / f"{suite}_{lang.lower()}.exe",
                    HOT_FUNCS.get(suite, {}).get(lang, ["main"]),
                    objdump_bin,
                )
                for lang in ("C", "Rust", "IRIS")
            }
            mca = (
                analyze_llvm_mca(suite, group, sdir, iris_ll, clang_bin, mca_bin, tmp_dir)
                if suite in priority_set and Path(mca_bin).is_file()
                else {}
            )
            dyn_ir = (
                profile_dynamic_ir(suite, sdir, iris_ll, clang_bin, tmp_dir, runtime_c)
                if suite in {"sieve", "quicksort", "fib", "fannkuch_redux", "collatz"}
                else {}
            )
            report["suites"][suite] = {
                "group": group,
                "runtime": entries,
                "pe": pe,
                "disasm": disasm,
                "remarks": {"C": remarks_c, "IRIS": remarks_iris},
                "mca": mca,
                "dynamic_ir": dyn_ir,
            }

    Path(args.out_json).write_text(json.dumps(report, indent=2), encoding="utf-8")
    write_markdown(report, Path(args.out_md))
    print(f"Wrote {args.out_json} and {args.out_md}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
