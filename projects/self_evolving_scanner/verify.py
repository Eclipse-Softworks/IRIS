"""Run the reconnaissance tests against a loopback banner server.

Authorised use only: everything here is 127.0.0.1.

    python projects/self_evolving_scanner/verify.py
"""

import os
import pathlib
import signal
import socket
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
IRIS = ROOT / "target" / "release" / ("iris.exe" if os.name == "nt" else "iris")
P = ROOT / "projects" / "self_evolving_scanner"
PORT = int(os.environ.get("BANNER_PORT", "19500"))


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


def wait_for_port(port, timeout=15.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), 0.25):
                return True
        except OSError:
            time.sleep(0.1)
    return False


def main():
    env = os.environ.copy()
    env["BANNER_MODE"] = "http"
    env["BANNER_PORT"] = str(PORT)

    server = subprocess.Popen(
        [str(IRIS), "run", str(P / "test_banner_server.iris")],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        start_new_session=(os.name != "nt"),
    )
    try:
        if not wait_for_port(PORT):
            print("banner server did not open port", PORT, file=sys.stderr)
            terminate_tree(server)
            try:
                print(server.communicate(timeout=5)[0], file=sys.stderr)
            except subprocess.TimeoutExpired:
                pass
            return 1

        print("== banner server ready on 127.0.0.1:%d (mode http)" % PORT, flush=True)
        for name in ("test_recon.iris", "test_recon_live.iris"):
            print("== iris run", name, flush=True)
            result = subprocess.run([str(IRIS), "run", str(P / name)], cwd=ROOT)
            if result.returncode != 0:
                return result.returncode
        return 0
    finally:
        terminate_tree(server)


if __name__ == "__main__":
    raise SystemExit(main())
