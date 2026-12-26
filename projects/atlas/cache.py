"""Durable loopback derivative cache. No origin deletion or remote fetches."""
from __future__ import annotations

from contextlib import contextmanager
from hashlib import sha256
import io
from importlib.util import find_spec
import json
from pathlib import Path
import re
from threading import Lock, RLock
import time

from retention import DAY, Ledger, connect

LIMIT = 16 * 1024 * 1024
KEY = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,159}")
WIDTHS = (160, 320, 640, 1280)
MAX_PIXELS = 32_000_000


class Conflict(ValueError):
    pass


class Full(Exception):
    pass


class Cache:
    def __init__(self, database, *, capacity=512 * 2**20, grace=2, clock=time.time, source=None,
                 advisor=False, profile=None):
        if capacity <= 0 or not 0 <= grace <= 30:
            raise ValueError("invalid cache budget or grace period")
        self.clock = clock
        self.capacity = capacity
        self.grace = grace
        self.advisor = advisor
        self.renderer = not advisor and find_spec("PIL") is not None
        if advisor and source:
            raise ValueError("advisor mode accepts metadata only")
        self.source = Path(source).resolve(strict=True) if source else None
        if self.source and not self.source.is_dir():
            raise ValueError("source must be a read-only image directory")
        self.db = connect(database)
        self.lock = RLock()
        self.render_locks = [Lock() for _ in range(64)]
        try:
            self.ledger = Ledger(self.db)
            with self.write() as now:
                self.ledger.configure(profile, now)
                if self.ledger.s["physical"] > self.capacity:
                    raise ValueError("budget below existing payloads, increase --capacity-mib")
                self.db.execute("""INSERT OR IGNORE INTO ranks
                     SELECT key,0 FROM payload WHERE key GLOB 'thumb-*' AND data IS NOT NULL""")
            self.sweep()
        except BaseException:
            self.db.close()
            raise

    def close(self):
        with self.lock:
            self.db.close()

    @contextmanager
    def write(self):
        # Serialize the read/modify/write and load only the committed aggregate.
        # IRIS has no mutable global state to undo on a SQLite rollback.
        with self.lock:
            try:
                self.db.execute("BEGIN IMMEDIATE")
                self.ledger.reload()
                state = self.ledger.s
                if state.get("advisor", False if state["events"] else self.advisor) != self.advisor:
                    raise ValueError("choose a separate database for advisor and cache modes")
                state["advisor"] = self.advisor
                for counter in ("inflation", "evictions", "evicted_bytes", "bypasses", "render_hits",
                                "saved_render_ms", "served_bytes"):
                    state.setdefault(counter, 0)
                now = max(self.clock() / DAY, self.ledger.s["last"])
                yield now
                self.ledger.s["last"] = now
                self.ledger.save()
                self.db.commit()
            except BaseException:
                self.db.rollback()
                self.ledger.reload()
                raise

    def sweep(self):
        with self.write() as now:
            s = self.ledger.s
            n, size = self.db.execute("""
                SELECT count(*), coalesce(sum(d.size),0) FROM payload p JOIN demand d USING(key)
                WHERE p.data IS NOT NULL AND p.reclaim<=?""", (now,)).fetchone()
            if n:
                self.db.execute("DELETE FROM ranks WHERE key IN (SELECT key FROM payload WHERE reclaim<=?)",
                                (now,))
                self.db.execute("UPDATE payload SET data=NULL WHERE data IS NOT NULL AND reclaim<=?", (now,))
                s["physical"] -= size
                s["reclaimed"] += size
                self.ledger.record(now, "sweep", objects=n, bytes=size,
                                   reason=f"Reclaimed {n} expired payloads")
            return n

    def hold(self, paused):
        with self.write() as now:
            self.ledger.hold(now, paused)

    def advise(self, events):
        """Commit one batch of real-time observations, or none on error."""
        if not self.advisor or type(events) is not list or not 1 <= len(events) <= 512:
            raise ValueError("expected an array of 1 to 512 observations")
        results = []
        with self.write() as now:
            for event in events:
                if not isinstance(event, dict) or set(event) != {"key", "bytes", "cost_ms"}:
                    raise ValueError("each observation requires key, bytes, cost_ms")
                key = event["key"]
                if not isinstance(key, str) or not KEY.fullmatch(key):
                    raise ValueError("invalid key")
                item = self.ledger.observe(now, key, event["bytes"], event["cost_ms"])
                item["ttl_seconds"] = max(1, round((item["expires"] - now) * DAY))
                results.append(item)
        return results

    def _object(self, key):
        if self.advisor:
            raise ValueError("advisor mode accepts metadata only")
        if not KEY.fullmatch(key):
            raise ValueError("invalid immutable key")
        return self.db.execute("""
            SELECT d.size,d.cost,d.d7,p.digest,p.data,p.reclaim FROM payload p
            JOIN demand d USING(key) WHERE p.key=?""", (key,)).fetchone()

    def _make_space(self, now, extra):
        """Reclaim generated derivatives only. A failed admission evicts nothing."""
        s = self.ledger.s
        deficit = s["physical"] + extra - self.capacity
        if deficit <= 0:
            return True
        if extra > self.capacity:
            return False
        # Prefer expired thumbnails in grace, then the least valuable live ones.
        victims = []
        total = 0
        for expired in (True, False):
            query = ("""SELECT key,priority,size FROM demand JOIN ranks USING(key)
                        WHERE d7<=? ORDER BY d7,key""" if expired else
                     """SELECT key,priority,size FROM ranks INDEXED BY by_priority
                        CROSS JOIN demand USING(key) WHERE d7>? ORDER BY priority,key""")
            for key, priority, size in self.db.execute(query, (now,)):
                victims.append((key,))
                total += size
                if total >= deficit:
                    self.db.executemany("DELETE FROM ranks WHERE key=?", victims)
                    self.db.executemany("UPDATE payload SET data=NULL WHERE key=?", victims)
                    if not expired:
                        s["inflation"] = max(s["inflation"], priority)
                    s["physical"] -= total
                    s["evictions"] += len(victims)
                    s["evicted_bytes"] += total
                    return True
        return False

    def _serve(self, now, key, data=None, cost=None, *, render=False):
        s = self.ledger.s
        prior = self._object(key)
        if data is None:
            if not prior or prior["data"] is None or now >= prior["reclaim"]:
                s["misses"] += 1
                return None
            data, cost = prior["data"], prior["cost"]
        if not 0 < len(data) <= LIMIT:
            raise ValueError("payload must contain 1 byte to 16 MiB")
        digest = sha256(data).hexdigest()
        if prior and prior["digest"] != digest:
            raise Conflict("key already names different bytes, version the key")
        present = prior and prior["data"] is not None
        extra = 0 if present else len(data)
        if not render and extra and s["physical"] + extra > self.capacity:
            raise Full("payload budget reached, existing leases protected")
        result = self.ledger.observe(now, key, len(data), cost,
                                     pressure=min(s["physical"] / self.capacity, 1.0))
        if render:
            s["renders"] += 1
            s["render_ms"] += cost
            if not self._make_space(now, extra):
                s["bypasses"] += 1
                return data, dict(**result, status="bypass", digest=digest)
        if result["fill"] or not present:
            if present and now < prior["reclaim"]:
                status = "restored"
                s["restored"] += 1
            else:
                status = "stored"
                s["puts"] += 1
            s["physical"] += extra
            self.db.execute("INSERT OR REPLACE INTO payload VALUES(?,?,?,?)",
                            (key, digest, data, result["expires"] + self.grace))
        else:
            status = "hit"
            s["hits"] += 1
            if result["expires"] > prior["d7"]:
                self.db.execute("UPDATE payload SET reclaim=? WHERE key=?",
                                (result["expires"] + self.grace, key))
        if key.startswith("thumb-"):
            history = self.db.execute("SELECT history FROM demand WHERE key=?", (key,)).fetchone()[0]
            rank = self.ledger.kernel.priority(s["inflation"], cost, len(data), json.loads(history)[1])
            self.db.execute("INSERT OR REPLACE INTO ranks VALUES(?,?)", (key, rank))
            if not render:
                s["render_hits"] += 1
                s["saved_render_ms"] += cost
        if status in ("restored", "hit"):
            s["served_bytes"] += len(data)
        return data, dict(**result, status=status, digest=digest)

    def put(self, key, data, cost=1.0):
        if key.startswith("thumb-"):
            raise ValueError("reserved thumbnail namespace")
        with self.write() as now:
            return self._serve(now, key, data, cost)[1]

    def get(self, key):
        with self.write() as now:
            return self._serve(now, key)

    def thumbnail(self, width, filename):
        if not self.source or not KEY.fullmatch(filename) or width not in WIDTHS:
            raise ValueError("invalid source or width")
        path = (self.source / filename).resolve()
        if path.parent != self.source or path.suffix.lower() not in (".png", ".jpg", ".jpeg", ".webp"):
            raise ValueError("expected a source JPEG, PNG or WebP")
        with path.open("rb") as stream:
            raw = stream.read(LIMIT + 1)
        return self.render(width, raw)

    def render(self, width, raw):
        if self.advisor or width not in WIDTHS or not 0 < len(raw) <= LIMIT:
            raise ValueError("invalid image size or width")
        from PIL import Image
        digest = sha256(raw).hexdigest()
        key = f"thumb-{width}-{Image.__version__}-" + digest
        # Only one decoder per stripe. Waiters check the committed payload.
        with self.render_locks[int(digest[:4], 16) % len(self.render_locks)]:
            return self._render(width, raw, key)

    def _render(self, width, raw, key):
        from PIL import Image, ImageOps, UnidentifiedImageError
        existing = self.get(key)
        if existing:
            return existing
        # Decoding never holds the database transaction or touches an original.
        start = time.perf_counter_ns()
        try:
            with Image.open(io.BytesIO(raw), formats=("PNG", "JPEG", "WEBP")) as image:
                if image.width * image.height > MAX_PIXELS:
                    raise ValueError("source exceeds 32 megapixels")
                thumb = ImageOps.exif_transpose(image)
                thumb.thumbnail((width, width * 2), Image.Resampling.LANCZOS)
                rgb = thumb.convert("RGB")
                rgb.info.clear()
                buf = io.BytesIO()
                rgb.save(buf, format="JPEG", quality=85)
        except (UnidentifiedImageError, Image.DecompressionBombError, OSError) as e:
            raise ValueError("unable to decode image") from e
        cost = max(0.001, (time.perf_counter_ns() - start) / 1e6)
        with self.write() as now:
            return self._serve(now, key, buf.getvalue(), cost, render=True)

    def status(self):
        with self.lock:
            self.ledger.reload()
            report = self.ledger.report(self.clock() / DAY)
            report.update(capacity=self.capacity, grace_days=self.grace, source=bool(self.source),
                          renderer=self.renderer)
            return report

    def inventory(self, prefix="", offset=0):
        if not 0 <= offset <= 10000000 or len(prefix) > 160:
            raise ValueError("invalid inventory filter")
        with self.lock:
            now = max(self.ledger.s["last"], self.clock() / DAY)
            rows = self.db.execute("""
                SELECT d.key,d.size,d.cost,d.reason,d.d7,d.history,p.reclaim,p.data IS NOT NULL
                FROM demand d LEFT JOIN payload p USING(key)
                WHERE substr(d.key,1,length(?))=?
                ORDER BY d.d7 DESC,d.key LIMIT 51 OFFSET ?""", (prefix, prefix, offset)).fetchall()
            result = []
            for key, size, cost, reason, expiry, raw, reclaim, present in rows[:50]:
                history = json.loads(raw)
                if self.advisor:
                    status = "Expired" if expiry <= now else "Advised"
                else:
                    status = ("Released" if not present else "Pending sweep" if reclaim <= now else
                              "Grace" if expiry <= now else "Retained")
                result.append(dict(key=key, bytes=size, cost_ms=cost, last=history[0],
                                   requests=int(history[4]), lease=reason, expires=expiry,
                                   reclaim=reclaim, status=status))
            return dict(objects=result, more=len(rows) > 50)
