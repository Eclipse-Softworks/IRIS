"""Atlas local service, evaluation CLI and operator console."""
from __future__ import annotations

import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import sys
import threading
import time
from urllib.parse import parse_qs, urlsplit

from cache import Cache, Conflict, Full, LIMIT
from native import ROOT, build
from retention import DAY, calibrate, replay

FILES = {"/": ("index.html", "text/html"), "/atlas.js": ("atlas.js", "text/javascript"),
         "/atlas.css": ("atlas.css", "text/css")}


def metrics(data):
    lines = [f"atlas_{key} {data[key]}" for key in (
        "requests", "events", "generation", "keys", "windows", "physical", "capacity",
        "hits", "misses", "renders", "render_ms", "reclaimed", "restored",
        "render_hits", "saved_render_ms", "served_bytes", "evictions", "evicted_bytes", "bypasses")]
    for row in data["tracks"]:
        for key in ("byte_days", "object_days", "bytes_now", "keys_now", "fills", "work_ms"):
            lines.append(f'atlas_policy_{key}{{policy="{row["name"]}"}} {row[key]}')
    return ("\n".join(lines) + "\n").encode()


class LocalServer(ThreadingHTTPServer):
    # Never allocate an unbounded number of image decoders.
    daemon_threads = False
    request_queue_size = 24

    def __init__(self, cache, port=8765, report=None):
        self.cache = cache
        self.reports = report if isinstance(report, list) else ([report] if report else [])
        self.slots = threading.BoundedSemaphore(8)
        self.sweep_at = time.monotonic() + 60
        super().__init__(("127.0.0.1", port), Handler)

    def process_request(self, request, address):
        self.slots.acquire()
        try:
            super().process_request(request, address)
        except BaseException:
            self.slots.release()
            raise

    def process_request_thread(self, request, address):
        try:
            super().process_request_thread(request, address)
        finally:
            self.slots.release()

    def service_actions(self):
        if time.monotonic() >= self.sweep_at:
            self.cache.sweep()
            self.sweep_at = time.monotonic() + 60


class Handler(BaseHTTPRequestHandler):
    server_version = "Atlas/0.2"

    def setup(self):
        super().setup()
        self.connection.settimeout(15)

    def log_message(self, fmt, *args):
        # Object identifiers can be private. Keep them out of access logs.
        if os.getenv("ATLAS_LOG"):
            super().log_message("%s %s", self.command, getattr(self, "status", "-"))

    def reply(self, body, code=200, content="application/json", headers=None):
        if not isinstance(body, bytes):
            body = json.dumps(body, ensure_ascii=True, allow_nan=False).encode()
        self.status = code
        self.send_response(code)
        self.send_header("Content-Type", content)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Cross-Origin-Resource-Policy", "same-origin")
        self.send_header("Content-Security-Policy",
                         "default-src 'self'; img-src 'self' blob:; style-src 'self' 'unsafe-inline'; "
                         "frame-ancestors 'none'; object-src 'none'; base-uri 'none'")
        for key, value in (headers or {}).items():
            self.send_header(key, str(value))
        self.end_headers()
        self.wfile.write(body)

    def dispatch(self):
        port = self.server.server_port
        host = self.headers.get("Host")
        origin = self.headers.get("Origin", "http://" + (host or ""))
        if host not in (f"127.0.0.1:{port}", f"localhost:{port}") or origin != "http://" + host:
            return self.reply({"error": "local clients only"}, 403)
        if self.headers.get("Sec-Fetch-Site") in ("cross-site", "same-site"):
            return self.reply({"error": "cross-origin requests disabled"}, 403)
        target = urlsplit(self.path)
        path = target.path
        cache = self.server.cache
        if self.command == "GET":
            if path in FILES:
                file, mime = FILES[path]
                return self.reply((ROOT / "web" / file).read_bytes(), content=mime + "; charset=utf-8")
            if path == "/health":
                return self.reply({"ok": True, "engine": "IRIS", "abi": 2})
            if path == "/metrics":
                return self.reply(metrics(cache.status()), content="text/plain; version=0.0.4")
            if path == "/v1/status":
                return self.reply(dict(cache.status(), comparison=bool(self.server.reports),
                                       report_count=len(self.server.reports)))
            if path == "/v1/report" and self.server.reports:
                return self.reply(self.server.reports[0])
            if path == "/v1/reports":
                return self.reply(self.server.reports)
            if path == "/v1/objects":
                q = parse_qs(target.query, max_num_fields=4)
                return self.reply(cache.inventory(q.get("prefix", [""])[0],
                                                  int(q.get("offset", ["0"])[0])))
            if not cache.advisor and path.startswith("/v1/cache/"):
                return self.payload(cache.get(path.removeprefix("/v1/cache/")), False)
            if path.startswith("/v1/thumb/") and cache.source:
                width, filename = path.removeprefix("/v1/thumb/").split("/", 1)
                return self.payload(cache.thumbnail(int(width), filename), True)
        else:
            if self.headers.get("X-Atlas") != "1":
                return self.reply({"error": "include X-Atlas: 1"}, 403)
            if self.command == "POST" and path in ("/v1/hold", "/v1/resume"):
                cache.hold(path == "/v1/hold")
                return self.reply({"stage": cache.status()["stage"]})
            if cache.advisor and self.command == "POST" and path == "/v1/observe":
                size = int(self.headers.get("Content-Length", "-1"))
                if not 0 < size <= 256 * 1024 or self.headers.get("Transfer-Encoding"):
                    return self.reply({"error": "expected a fixed body up to 256 KiB"}, 413)
                body = self.rfile.read(size)
                if len(body) != size:
                    raise ValueError("incomplete body")
                return self.reply({"decisions": cache.advise(json.loads(body))})
            thumbnail = self.command == "POST" and path.startswith("/v1/thumb/")
            if not cache.advisor and (thumbnail or self.command == "PUT" and path.startswith("/v1/cache/")):
                if thumbnail and not cache.renderer:
                    return self.reply({"error": "install requirements.txt and restart to render thumbnails"}, 503)
                size = int(self.headers.get("Content-Length", "-1"))
                if not 0 < size <= LIMIT or self.headers.get("Transfer-Encoding"):
                    return self.reply({"error": "expected fixed payload of 1 byte to 16 MiB"}, 413)
                data = self.rfile.read(size)
                if len(data) != size:
                    raise ValueError("incomplete body")
                if thumbnail:
                    return self.payload(cache.render(int(path.removeprefix("/v1/thumb/")), data), True)
                cost = float(self.headers.get("X-Render-Ms", "1"))
                meta = cache.put(path.removeprefix("/v1/cache/"), data, cost)
                return self.reply(meta, 201 if meta["fill"] else 200)
        return self.reply({"error": "not found"}, 404)

    def payload(self, pair, image):
        if not pair:
            return self.reply({"error": "cache miss"}, 404)
        data, meta = pair
        headers = {"X-Atlas-Status": meta["status"], "X-Atlas-Key": meta["key"],
                   "X-Atlas-Policy": meta["policy"], "ETag": '"' + meta["digest"] + '"',
                   "X-Atlas-Lean-Days": meta["lean_days"], "X-Atlas-Reserve-Days": meta["reserve_days"]}
        if meta["status"] != "bypass":
            headers["X-Atlas-Expires"] = int(meta["expires"] * DAY)
        if self.command == "GET" and self.headers.get("If-None-Match") == headers["ETag"]:
            return self.reply(b"", 304, headers=headers)
        return self.reply(data, content="image/jpeg" if image else "application/octet-stream", headers=headers)

    def handle_api(self):
        try:
            self.dispatch()
        except Conflict as error:
            self.reply({"error": str(error)}, 409)
        except Full as error:
            self.reply({"error": str(error)}, 507)
        except (ValueError, OverflowError) as error:
            self.reply({"error": str(error)}, 400)
        except FileNotFoundError:
            self.reply({"error": "file unavailable"}, 404)
        except (ConnectionError, TimeoutError):
            self.close_connection = True
        except Exception as error:
            print(f"Atlas request failed ({type(error).__name__})", file=sys.stderr)
            self.reply({"error": "operation failed"}, 500)

    do_GET = do_PUT = do_POST = handle_api


def serve(args):
    if args.source:
        try:
            import PIL.Image  # noqa: F401
        except ImportError:
            raise ValueError("install requirements.txt for local image rendering") from None
    if args.db is None:
        args.db = ROOT / "data" / ("advisor.sqlite" if args.advisor else "atlas.sqlite")
    args.db.parent.mkdir(parents=True, exist_ok=True)
    reports = []
    for path in args.report:
        report = json.loads(path.read_text(encoding="utf-8"))
        if (not isinstance(report, dict) or report.get("version") != 1
                or report.get("kind") != "replay" or len(report.get("tracks", [])) != 8):
            raise ValueError(f"invalid report {path}")
        reports.append(report)
    cache = Cache(args.db, source=args.source, advisor=args.advisor, profile=profile(args),
                  capacity=args.capacity_mib * 2**20,
                  grace=args.grace_hours / 24)
    try:
        with LocalServer(cache, args.port, reports) as server:
            print(f"Atlas · http://127.0.0.1:{server.server_port}/ · {args.db.resolve()}", flush=True)
            if args.open:
                import webbrowser
                webbrowser.open_new_tab(f"http://127.0.0.1:{server.server_port}/")
            server.serve_forever()
    finally:
        cache.close()


def profile(args):
    if args.profile:
        data = json.loads(args.profile.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            raise ValueError("invalid profile")
        return data
    return None


def train(args):
    result = calibrate(args.trace, args.until)
    with args.output.open("x", encoding="utf-8") as f:
        json.dump(result, f, indent=2, allow_nan=False)
        f.write("\n")
    print("Qualified", result["policy"], "in both cohorts.", result["id"])


def evaluate(args):
    result = replay(args.trace, args.until, profile(args))
    result.update(label=args.label or args.trace.name, kind="replay")
    if args.output:
        with args.output.open("x", encoding="utf-8") as f:
            json.dump(result, f, indent=2, allow_nan=False)
            f.write("\n")
    print(f'{result["events"]:,} events · {result["requests"]:,} requests · '
          f'{result["elapsed_days"]:.2f} days · {result["stage"]}')
    print(f'{"Policy":12} {"Fills":>10} {"Work ms":>12} {"Byte-days":>17} {"vs 90d":>10}')
    for p in result["tracks"]:
        saving = "—" if p["saved_pct"] is None else f'{p["saved_pct"]:+.2f}%'
        print(f'{p["name"]:12} {p["fills"]:10,d} {p["work_ms"]:12,.1f} '
              f'{p["byte_days"]:17,.1f} {saving:>10}')


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    commands = ap.add_subparsers(required=True)
    commands.add_parser("build", help="compile the IRIS core").set_defaults(run=lambda _: build(True))
    cli = commands.add_parser("calibrate", help="qualify a starting policy on historical requests")
    cli.add_argument("trace", type=Path)
    cli.add_argument("--until", type=float, required=True, help="exclusive training cutoff in Unix seconds")
    cli.add_argument("-o", "--output", type=Path, required=True)
    cli.set_defaults(run=train)
    cli = commands.add_parser("serve", help="start the local service")
    cli.add_argument("--db", type=Path)
    cli.add_argument("--profile", type=Path, help="approve a qualified starting policy for a new database")
    kind = cli.add_mutually_exclusive_group()
    kind.add_argument("--source", type=Path, help="optional read-only source image directory")
    kind.add_argument("--advisor", action="store_true", help="accept only metadata on /v1/observe")
    cli.add_argument("--port", type=int, default=8765)
    cli.add_argument("--open", action="store_true", help="open dashboard in the default browser")
    cli.add_argument("--capacity-mib", type=int, default=512)
    cli.add_argument("--grace-hours", type=float, default=48)
    cli.add_argument("--report", type=Path, action="append", default=[],
                     help="show an offline replay beside live data (repeatable)")
    cli.set_defaults(run=serve)
    cli = commands.add_parser("replay", help="evaluate an ordered CSV in isolation")
    cli.add_argument("trace", type=Path)
    cli.add_argument("--profile", type=Path, help="start with a previously qualified policy")
    cli.add_argument("--until", type=float, help="observation end in Unix seconds")
    cli.add_argument("--label")
    cli.add_argument("-o", "--output", type=Path, help="write a new JSON report")
    cli.set_defaults(run=evaluate)
    args = ap.parse_args(argv)
    try:
        args.run(args)
    except KeyboardInterrupt:
        return 0
    except (ValueError, OSError, RuntimeError, OverflowError) as e:
        ap.error(str(e))
    return 0


if __name__ == "__main__":
    sys.exit(main())
