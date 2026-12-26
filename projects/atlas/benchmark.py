"""Measure cold, warm and uncached local HTTP requests against identical inputs."""
import argparse
from collections import OrderedDict
from contextlib import closing
import hashlib
import http.client
import json
from pathlib import Path
from statistics import median
import tempfile
from threading import Thread
from time import perf_counter_ns

from atlas import LocalServer
from cache import Cache, LIMIT, WIDTHS


def measure(database, inputs, width, rounds, capacity):
    with closing(Cache(database, capacity=capacity)) as cache:
        if not cache.renderer:
            raise ValueError("Install requirements.txt for the image benchmark")
        with LocalServer(cache, 0) as server:
            thread = Thread(target=server.serve_forever, args=(0.05,))
            thread.start()
            try:
                results, hashes = [], []
                for _ in range(rounds):
                    for raw in inputs:
                        start = perf_counter_ns()
                        with closing(http.client.HTTPConnection(*server.server_address, timeout=30)) as conn:
                            conn.request("POST", f"/v1/thumb/{width}", raw, {"X-Atlas": "1"})
                            res = conn.getresponse()
                            body = res.read()
                        results.append((perf_counter_ns() - start) / 1e6)
                        if res.status != 200 or not body.startswith(b"\xff\xd8"):
                            raise ValueError(f"render failed with HTTP {res.status}")
                        hashes.append((hashlib.sha256(body).digest(), len(body)))
            finally:
                server.shutdown()
                thread.join()
            s = cache.status()
            return hashes, dict(requests=len(results), renders=s["renders"], reuses=s["render_hits"],
                                bypasses=s["bypasses"], evictions=s["evictions"], stored_bytes=s["physical"],
                                first_pass_ms=round(sum(results[:len(inputs)]), 2),
                                later_median_ms=round(median(results[len(inputs):]), 2),
                                total_ms=round(sum(results), 2))


def lru_fills(keys, outputs, capacity):
    resident = OrderedDict()
    used = fills = 0
    for key, (_, size) in zip(keys, outputs, strict=True):
        if key in resident:
            resident.move_to_end(key)
            continue
        fills += 1
        if size > capacity:
            continue
        while used + size > capacity:
            used -= resident.popitem(last=False)[1]
        resident[key] = size
        used += size
    return fills


def run(paths, width, rounds, capacity):
    inputs = []
    for path in paths:
        with path.open("rb") as f:
            data = f.read(LIMIT+1)
        if not 0 < len(data) <= LIMIT:
            raise ValueError("use source files of 1 byte to 16 MiB")
        inputs.append(data)
    with tempfile.TemporaryDirectory() as tmp:
        a, baseline = measure(Path(tmp)/"bypass.sqlite", inputs, width, rounds, 1)
        b, cached = measure(Path(tmp)/"cache.sqlite", inputs, width, rounds, capacity)
        if a != b or baseline["renders"] != len(a) or cached["stored_bytes"] > capacity:
            raise RuntimeError("cache output or accounting mismatch")
        keys = [hashlib.sha256(raw).digest() for raw in inputs] * rounds
        return dict(identical=True, width=width, input_files=len(paths), rounds=rounds,
                    modeled_lru_renders=lru_fills(keys, a, capacity),
                    capacity_bytes=capacity, bypass=baseline, cache=cached,
                    total_speedup=round(baseline["total_ms"]/cached["total_ms"], 2))


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("images", type=Path, nargs="+")
    cli.add_argument("--rounds", type=int, default=10)
    cli.add_argument("--width", type=int, choices=WIDTHS, default=320)
    cli.add_argument("--capacity-bytes", type=int, default=512*2**20)
    args = cli.parse_args()
    if args.rounds < 2 or args.capacity_bytes < 1:
        cli.error("use at least two rounds and a positive budget")
    print(json.dumps(run(args.images, args.width, args.rounds, args.capacity_bytes), indent=2))
