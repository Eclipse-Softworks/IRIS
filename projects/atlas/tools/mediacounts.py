"""Collect a bounded sample of public Wikimedia render demand, never crawl the site."""
import argparse
import bz2
from concurrent.futures import ThreadPoolExecutor
import csv
import datetime as dt
import json
from pathlib import Path
import re
import time
import urllib.request

ROOT = "https://dumps.wikimedia.org/other/mediacounts/daily"
LIMIT = 393216
KEY = re.compile(rb"/math/0/([0-9a-f])/[0-9a-f]/(0\1[0-9a-f]{30})\.png")


def sample(day, prefix="00"):
    url = f"{ROOT}/{day.year}/mediacounts.{day}.v00.tsv.bz2"
    req = urllib.request.Request(url, headers={
        "User-Agent": "IRIS-Atlas/0.1 (https://github.com/Eclipse-Softworks/IRIS)",
        "Range": f"bytes=0-{LIMIT-1}"})
    with urllib.request.urlopen(req, timeout=25) as response:
        if response.status != 206 or not response.headers["Content-Range"].startswith("bytes 0-"):
            raise ValueError("server did not honor a bounded range")
        raw = bz2.BZ2Decompressor().decompress(response.read(LIMIT), max_length=4_000_000)
    rows = raw.split(b"\n")[:-1]
    end = {"00": b"/math/0/1/", "01-04": b"/math/0/5/", "05-08": b"/math/0/9/"}[prefix]
    if not rows or rows[-1].split(b"\t")[0] < end:
        raise ValueError("incomplete prefix")
    counts = []
    allowed = {"00": b"0", "01-04": b"1234", "05-08": b"5678"}[prefix]
    for row in rows:
        path, size, total, *_ = row.split(b"\t")
        key = KEY.fullmatch(path)
        if key and key[1] in allowed and int(size) and int(total):
            counts.append((key[2].decode(), max(1, round(int(size) / int(total))), int(total)))
    if not counts:
        raise ValueError("no math images")
    return counts


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--start", type=dt.date.fromisoformat, required=True)
    ap.add_argument("--days", type=int, choices=range(1, 367), metavar="1..366", required=True)
    ap.add_argument("--output", type=Path, required=True)
    ap.add_argument("--prefix", choices=("00", "01-04", "05-08"), default="00")
    args = ap.parse_args()
    directory = args.output.parent / ("samples" if args.prefix == "00" else "samples-" + args.prefix)
    directory.mkdir(parents=True, exist_ok=True)
    if args.output.exists():
        ap.error("choose a new output path")
    def collect(offset):
        day = args.start + dt.timedelta(days=offset)
        path = directory / f"{day}.json"
        if not path.exists():
            for attempt in range(3):
                if attempt:
                    time.sleep(5 * attempt)
                try:
                    rows = sample(day, args.prefix)
                    path.write_text(json.dumps(rows), encoding="ascii")
                    break
                except (ValueError, OSError) as exc:
                    print(day, exc, flush=True)
                    if attempt == 2:
                        raise
        result = json.loads(path.read_text(encoding="ascii"))
        if offset % 10 == 0:
            print(day, len(result), "keys", flush=True)
        return result

    # Stagger downloads and bound outstanding requests on slower links.
    with ThreadPoolExecutor(max_workers=4) as pool:
        pending = []
        for offset in range(args.days):
            day = args.start + dt.timedelta(days=offset)
            if not (directory / f"{day}.json").exists():
                time.sleep(1)
            pending.append(pool.submit(collect, offset))
        samples = [job.result() for job in pending]
    # Every URL is treated as immutable. Use its first observed average transfer
    # size. Day totals reveal neither inter-arrival order nor rendering time.
    sizes = {}
    with args.output.open("x", newline="", encoding="utf-8") as f:
        output = csv.writer(f)
        output.writerow(["timestamp", "key", "bytes", "cost_ms", "count"])
        for i, rows in enumerate(samples):
            ts = (args.start + dt.timedelta(days=i) - dt.date(1970, 1, 1)).days * 86400
            for key, size, total in rows:
                output.writerow([ts, key, sizes.setdefault(key, size), 1, total])
    print(len(sizes), "distinct keys", args.output)


if __name__ == "__main__":
    main()
