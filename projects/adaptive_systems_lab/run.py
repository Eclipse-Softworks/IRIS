"""Validate the experiments and package the native Windows evolution lab."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import textwrap
import zipfile

LAB = Path(__file__).resolve().parent
ROOT = LAB.parents[1]
CART = LAB.parent / "evolving_cart_controller"
FUSION = LAB.parent / "lifecycle_sensor_fusion"
OUTPUT = ROOT / "target" / "adaptive_systems_lab"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def compiler():
    binary = "iris.exe" if os.name == "nt" else "iris"
    for profile in ("release", "debug"):
        path = ROOT / "target" / profile / binary
        if path.is_file():
            return path
    path = shutil.which(binary)
    if not path:
        raise SystemExit("Build IRIS with cargo build --release first.")
    return path


def run(*args, interpreter=False):
    env = os.environ.copy()
    env.pop("IRIS_FORCE_INTERP", None)
    if interpreter:
        env["IRIS_FORCE_INTERP"] = "1"
    result = subprocess.run([compiler(), *args], cwd=ROOT, env=env,
                            capture_output=True, text=True, encoding="utf-8")
    if result.returncode:
        raise RuntimeError(result.stdout[-1000:] + result.stderr)
    return result.stdout


def capture(directory):
    log = directory / "audit.jsonl"
    head = directory / "head.json"
    rule = CART / "constitution.txt"
    candidates = ["pd_with_history", "lqr_unclamped", "lqr_saturated"]
    args = []
    for name in candidates:
        args.extend(["--candidate", CART / "candidates" / f"{name}.iris"])
    report = run("evolve-live", "--plant", CART / "plant.iris",
                 "--baseline", CART / "baseline.iris", *args,
                 "--cases", CART / "cases.json", "--constitution", rule,
                 "--constitution-sha256", hashlib.sha256(rule.read_bytes()).hexdigest(),
                 "--audit", log, "--audit-head", head,
                 "--min-output=-10", "--max-output", "10", "--setpoints", "1,5,-2,3",
                 "--hold", "8", "--dt", "0.02", "--offer-every", "4",
                 "--require-allocation-free",
                 # The replay shows what the rating does in service. With fresh
                 # trials the second candidate would never get to drive.
                 "--trials", "0", "--no-result-watch")
    print(report)
    audit = log.read_text(encoding="utf-8")
    records = [json.loads(line) for line in audit.splitlines()]
    checkpoint = json.loads(head.read_text(encoding="utf-8"))["head"]
    require(checkpoint["hash"] == records[-1]["hash"] and
            checkpoint["sequence"] == len(records) and
            f"audit chain verified: head {len(records)}:{checkpoint['hash']}" in report,
            "IRIS did not verify the captured audit head")
    events = [r["event"] for r in records]
    decisions = re.findall(r"\[t=\s*([\d.]+)s\]\s+(installed|rejected|promoted|rolled back)\s+([^:]+):", report)
    require(decisions == [
        ("0.00", "installed", "generation 1"), ("4.00", "rejected", candidates[0]),
        ("8.00", "promoted", candidates[1]), ("8.00", "rolled back", "generation 2"),
        ("12.00", "promoted", candidates[2])], "Unexpected controller schedule")
    require("allocation-free proof failed" in report and report.count("7/7 gates") == 2
            and "1600 steps;" in report and "active generation 3" in report,
            "Unexpected controller results")
    observations = [e["evidence"] for e in events if e["kind"] == "observation"]
    require(len(observations) == 1 and observations[0]["allowed"] == "false",
            "Expected one rejected runtime observation")
    return dict(report=report, audit=audit, head=checkpoint,
                proposal=float(observations[0]["output"]))


def validate_cart(data, rows):
    cart = rows["cart"]
    segments = re.findall(r"^\s*(-?[\d.]+)\s+([+-][\d.]+)\s+.*?\s+([\d.]+)\s+(\d+)$",
                          data["report"], re.MULTILINE)
    require(len(cart) == 1600 and len(segments) == len(rows["error"]) == 4,
            "Incomplete cart trace")
    require(math.isclose(rows["proposal"][0][0], data["proposal"], abs_tol=1e-8),
            "Replay disagrees with the rejected force")
    for i, (target, error, peak, gen) in enumerate(segments):
        part = cart[i * 400:(i + 1) * 400]
        end_x = cart[(i+1)*400][1] if i < 3 else rows["end"][0][0]
        require(all(r[0] == float(target) for r in part)
                and abs(float(error) - rows["error"][i][0]) <= 0.000051
                and abs(float(target) - end_x - float(error)) <= 0.000051
                and abs(max(abs(r[2]) for r in part) - float(peak)) <= 0.00051
                and int(gen) == (1 if i == 0 else 3), f"Cart segment {i+1} disagrees")
    end_x, base_x = rows["end"][0]
    cart.append([cart[-1][0], end_x, cart[-1][2], base_x])
    data["cart"] = cart


def validate_sensors(data, sensors, report):
    require(len(sensors) == 600, "Incomplete sensor trace")
    rms = [math.sqrt(sum((r[j]-r[0])**2 for r in sensors[20:]) / 580) for j in (1, 2, 3)]
    expected = re.search(r"sensor a ([\d.]+), sensor b ([\d.]+), fused ([\d.]+)", report)
    require(expected and all(math.isclose(a, float(b), abs_tol=1e-10)
                             for a, b in zip(rms, expected.groups())), "Sensor RMS mismatch")
    spikes = sum(r[4] for r in sensors)
    rejected = sum(r[4] and not r[5] for r in sensors)
    false = sum(not r[4] and not r[5] for r in sensors)
    require(f"{spikes} injected, {rejected} rejected; good readings rejected: {false}" in report,
            "Sensor rejection counts differ")
    data.update(sensors=sensors, rms=rms, spikes=spikes, rejected=rejected,
                goodRejected=false, sensorReport=report)


def write_evidence(directory, data):
    """Keep raw output alongside a paginated summary for the native viewer."""
    head = data["head"]
    records = [json.loads(line) for line in data["audit"].splitlines()]
    lines = [
        "CONTROLLER    /    Native evolve-live capture",
        f"IRIS verified {head['sequence']} audit records at capture. SHA-256 chain head",
        head["hash"],
        "",
        "The animation reconstructs the captured schedule using the simulated IRIS cart.",
        "Both replay backends matched. Four final errors, peak forces and the rejected command matched the capture.",
        f"Generation 2 requested {data['proposal']:.3f} N. Generation 1 applied {data['cart'][400][2]:.3f} N.",
        "",
        "SENSOR FUSION    /    Fixed seed 20261018",
        "RMS error after 20 warm-up readings, in centimetres",
        "Sensor A %.3f     Sensor B %.3f     Fused %.3f" % tuple(v * 100 for v in data["rms"]),
        f"{data['rejected']} of {data['spikes']} spikes rejected. Valid sensor B readings lost: {data['goodRejected']}.",
        "",
        "Next pages show decision records and the original output.",
        "These measurements describe simulations. No physical device was connected.",
        "",
    ]
    for record in records:
        event = record["event"]
        detail = event.get("gate", "")
        if "generation" in event:
            detail += f"    generation {event['generation']}"
        lines.append(f"{record['sequence']:02}    {event['kind']:<24} {detail}")
    report = data["report"] + "\n" + data["sensorReport"]
    lines.extend(["", "ORIGINAL OUTPUT"])
    for line in report.splitlines():
        lines.extend(textwrap.wrap(line, 104, replace_whitespace=False) or [""])
    for name, contents in {
        "report.txt": report,
        "evidence.txt": "\n".join(lines),
        "audit.jsonl": data["audit"],
        "audit.head.json": json.dumps({"schema": "iris-evolution-audit-head/1", "head": head}),
    }.items():
        (directory / name).write_bytes(contents.encode("utf-8"))


def package(data):
    host = Path(compiler()).parent / "iris_ui_host.dll"
    require(host.is_file(), f"Build iris_ui_host alongside the compiler first. Expected {host}")
    dlls = (Path(p.strip('"')) / "LLVM-C.dll" for p in os.get_exec_path() if p)
    llvm = os.environ.get("IRIS_LLVM_C_API") or next((p for p in dlls if p.is_file()), None)
    require(llvm and Path(llvm).is_file(), "Set IRIS_LLVM_C_API to the installed LLVM-C.dll")
    # Use Cargo's artifact path even with a custom target directory.
    built = subprocess.run(["cargo", "build", "--locked", "--example", "iris_lab_engine",
                            "--message-format=json-render-diagnostics"], cwd=ROOT, check=True,
                           stdout=subprocess.PIPE, text=True, encoding="utf-8")
    artifacts = (json.loads(line) for line in built.stdout.splitlines())
    engine = next(Path(name) for item in artifacts
                  if item.get("target", {}).get("name") == "iris_lab_engine"
                  for name in item.get("filenames", []) if name.endswith(".dll"))
    OUTPUT.mkdir(parents=True, exist_ok=True)
    app = OUTPUT / "IRIS-Evolution"
    with tempfile.TemporaryDirectory() as staging:
        folder = Path(staging)
        binary = folder / "IRIS-Lab.exe"
        run("--strict-ownership", "--strict-effects", "build", "--gui",
            LAB / "main.iris", "-o", binary)
        shutil.copy2(host, folder / host.name)
        shutil.copy2(engine, folder / "iris_lab_engine.dll")
        shutil.copy2(llvm, folder / "LLVM-C.dll")
        shutil.copy2(ROOT / "LICENSE", folder / "LICENSE-IRIS.txt")
        shutil.copy2(LAB.parent / "day_trader" / "LICENSE-LLVM.txt", folder)
        write_evidence(folder, data)
        env = dict(os.environ, IRIS_LEAK_CHECK="1")
        env.pop("IRIS_UI_HOST_LIB", None)
        env["IRIS_LLVM_C_API"] = str(folder / "LLVM-C.dll")
        with tempfile.TemporaryDirectory() as external:
            env["LOCALAPPDATA"] = external
            smoke = subprocess.run([binary, "--snapshots", OUTPUT], cwd=external, env=env,
                                   capture_output=True, timeout=90)
            require(smoke.returncode == 0 and b"iris leak check:" not in smoke.stderr,
                    f"Native check failed ({smoke.returncode}) {smoke.stderr.decode(errors='replace')}")
            trials = list((Path(external) / "IRIS" / "Lab").glob("trial-*"))
            require(len(trials) == 2, "Expected clean and noisy trials")
            for trial in trials:
                records = [json.loads(line) for line in (trial / "audit.jsonl").read_text().splitlines()]
                hashes = {e["event"]["candidate_hash"] for e in records}
                for name in ("searched.iris", "searched_bounded.iris"):
                    require(hashlib.sha256((trial / name).read_bytes()).hexdigest() in hashes,
                            f"Missing audit entry for {name}")
            print("Native clean and noisy trials passed. Both generated sources match each audit.")
        app.mkdir(exist_ok=True)
        with zipfile.ZipFile(OUTPUT / "IRIS-Lab.zip", "w", zipfile.ZIP_DEFLATED) as bundle:
            for file in folder.iterdir():
                if file.is_file() and file.suffix in {".exe", ".dll", ".txt", ".json", ".jsonl"}:
                    shutil.copy2(file, app / file.name)
                    bundle.write(file, app.name + "/" + file.name)
    return app / binary.name


def build():
    with tempfile.TemporaryDirectory() as tmp:
        data = capture(Path(tmp))
    report = run("--emit", "eval", FUSION / "simulate.iris")
    print(report)
    args = ("--strict-ownership", "--strict-effects", "--emit", "eval", LAB / "trace.iris")
    native = run(*args)
    interpreted = run(*args, interpreter=True)
    rows = {k: [] for k in ("cart", "sensor", "proposal", "error", "end")}
    for line in native.splitlines():
        tag, sep, values = line.partition(",")
        if sep and tag in rows:
            rows[tag].append(json.loads("[" + values + "]"))
    require(native.splitlines() == interpreted.splitlines(), "IRIS backends disagree on the trace")
    validate_cart(data, rows)
    validate_sensors(data, rows["sensor"], report)
    print("Checked both replay backends, four cart segments and 600 sensor samples.")
    binary = package(data)
    print(binary)
    return binary


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--open", action="store_true", help="Launch the native IRIS lab")
    options = parser.parse_args()
    executable = build()
    if options.open:
        subprocess.Popen([executable], cwd=executable.parent)
