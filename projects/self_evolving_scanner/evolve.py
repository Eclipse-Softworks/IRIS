"""Self-evolution loop for the IRIS port scanner.

Authorised use only: defaults to loopback. Run from the repository root:
    python projects/self_evolving_scanner/evolve.py
"""

import atexit
import hashlib
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
IRIS = ROOT / "target" / "release" / ("iris.exe" if os.name == "nt" else "iris")
P = ROOT / "projects" / "self_evolving_scanner"
A = ROOT / "target" / "self_evolving_scanner"
A.mkdir(parents=True, exist_ok=True)


def run(cmd, check=True, **kwargs):
    print("== " + " ".join(str(c) for c in cmd), flush=True)
    result = subprocess.run([str(c) for c in cmd], cwd=ROOT, **kwargs)
    if check and result.returncode != 0:
        raise SystemExit(f"command failed ({result.returncode}): {cmd[0]}")
    return result


def shadow_canary_failure(audit_path):
    """Return (candidate_error, baseline_error) from the audit, or None."""
    if not audit_path.exists():
        return None
    for line in reversed(audit_path.read_text().splitlines()):
        event = json.loads(line).get("event", {})
        if event.get("kind") == "gate_failed" and event.get("gate") == "shadow_canary":
            detail = event.get("evidence", {}).get("detail", "")
            match = re.search(
                r"candidate error (\d+) did not improve baseline error (\d+)", detail
            )
            if match:
                return int(match.group(1)), int(match.group(2))
    return None


def terminate_tree(proc):
    """`iris run` launches a compiled child, so terminate the whole tree."""
    if proc.poll() is not None:
        return
    if os.name == "nt":
        subprocess.run(
            ["taskkill", "/F", "/T", "/PID", str(proc.pid)],
            capture_output=True,
        )
    else:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def start_banner_server(port=19500):
    """Serve a fingerprintable HTTP banner on loopback for the demo scans."""
    env = os.environ.copy()
    env["BANNER_MODE"] = "http"
    env["BANNER_PORT"] = str(port)
    proc = subprocess.Popen(
        [str(IRIS), "run", str(P / "test_banner_server.iris")],
        cwd=ROOT,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=(os.name != "nt"),
    )
    atexit.register(terminate_tree, proc)
    deadline = time.time() + 15
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), 0.25):
                print(f"== banner server ready on 127.0.0.1:{port} (mode http)", flush=True)
                return proc
        except OSError:
            time.sleep(0.1)
    terminate_tree(proc)
    raise SystemExit("banner server did not start")


def scan(out):
    env = os.environ.copy()
    env.setdefault("SCAN_HOST", "127.0.0.1")
    env.setdefault("SCAN_FROM", "19500")
    env.setdefault("SCAN_TO", "19503")
    env["SCAN_TELEMETRY"] = str(out)
    env["SCAN_SCRIPTS"] = str(P / "scripts.conf")
    # DNS enumeration is public but not loopback; keep it out of the default run.
    env.pop("SCAN_DNS", None)
    env.pop("SCAN_DNS_WORDS_FILE", None)
    run([IRIS, "run", P / "scanner.iris"], env=env)


server = start_banner_server()

# 1. Scan with the current policy.
before = A / "telemetry.before.json"
scan(before)
tel = json.loads(before.read_text())
rtt = float(tel["mean_rtt_ms"])
hit = float(tel["hit_ratio"])
print(f"== telemetry: mean RTT {rtt:.3f} ms, banner-hit ratio {hit:.2f}")

# The recon phase must survive the evolution loop: fingerprint the demo HTTP
# banner, produce an OS guess, and fire the matching script.
demo = next((f for f in tel["fingerprints"] if f["port"] == 19500), None)
if demo is None or demo["service"] != "http" or demo["product"] != "nginx":
    raise SystemExit(f"fingerprinting regressed: {tel['fingerprints']}")
if not tel["os"]["family"]:
    raise SystemExit(f"OS detection produced no family: {tel['os']}")
finding_names = sorted(f["name"] for f in tel["findings"])
if "http_server" not in finding_names:
    raise SystemExit(f"script engine regressed: {finding_names}")
print(f"== recon: {demo['product']} {demo['version']} "
      f"({demo['confidence']}), os {tel['os']['family']} "
      f"({tel['os']['confidence']}), findings {finding_names}")

# 2. Turn live telemetry into canary cases: the ideal banner timeout at the
#    observed round-trip time and hit ratio (and at nearby conditions).
rtts = sorted({0.0, round(rtt, 6), round(2 * rtt, 6), round(4 * rtt, 6)})
hits = sorted({0.0, round(hit, 6), 0.5, 1.0})
cases = []
for r in rtts:
    for h in hits:
        expected = min(1000.0, max(50.0, 2 * r + 50 + 200 * (1 - h)))
        cases.append({"inputs": [round(r, 6), round(h, 6)], "expected": round(expected, 6)})
cases_path = P / "cases.json"
cases_path.write_text(json.dumps(cases, indent=2) + "\n")
print(f"== derived {len(cases)} canary cases from live telemetry ==")

# 3. Search for a better control law (genetic programming over f64 laws).
candidate = A / "candidate.iris"
candidate.unlink(missing_ok=True)
run([
    IRIS, "evolve-search", "--abi", "f64:2", "--cases", cases_path,
    "--out-candidate", candidate, "--generations", "30",
    "--pop-size", "50", "--seed", "7",
])

# 4. Gate it through all seven gates. Nothing is promoted unless this passes.
digest = hashlib.sha256((P / "constitution.txt").read_bytes()).hexdigest()
audit, head = A / "audit.jsonl", A / "audit.head.json"
audit.unlink(missing_ok=True)
head.unlink(missing_ok=True)
gate = run([
    IRIS, "evolve", "--abi", "f64:2",
    "--baseline", P / "policy.iris", "--candidate", candidate,
    "--cases", cases_path,
    "--constitution", P / "constitution.txt", "--constitution-sha256", digest,
    "--audit", audit, "--audit-head", head,
    "--min-output", "0", "--max-output", "1010",
    "--validate", "interpreter", "--require-allocation-free",
], check=False)

# 5. Promote the gated law, or recognise convergence.
#
# The gate is allowed to refuse: a candidate must beat the law that is already
# deployed. Once that law is essentially exact on the canary set, no new random
# candidate will beat it, and forcing a promotion would be gaming the gate. The
# harness calls that outcome "converged" only when the deployed law is within
# 0.01 ms per case of the target; every other gate failure is fatal.
if gate.returncode == 0:
    shutil.copy2(P / "policy.iris", A / "policy.previous.iris")
    (P / "policy.iris").write_text(candidate.read_text().replace("def policy(", "pub def policy("))
    print("== promoted evolved law into policy.iris ==")
else:
    failure = shadow_canary_failure(audit)
    if failure is None:
        raise SystemExit(f"evolution gate failed; see {audit}")
    candidate_error, baseline_error = failure
    per_case_ms = baseline_error / (len(cases) * 1e9)
    if per_case_ms >= 0.01:
        raise SystemExit(
            f"shadow canary failed and the deployed law is not converged "
            f"({per_case_ms:.6f} ms/case); see {audit}"
        )
    print(
        f"== gate refused promotion: the deployed law is already within "
        f"{per_case_ms:.6f} ms/case of the canary target"
    )
    print(
        f"== treating this as convergence; keeping policy.iris "
        f"(candidate error {candidate_error} vs baseline {baseline_error})"
    )

# 6. Scan again with the deployed law (newly promoted, or unchanged if converged).
after = A / "telemetry.after.json"
scan(after)
print("\nBEFORE:", before.read_text().strip())
print("AFTER: ", after.read_text().strip())

