"""Chronological ledger shared by the live cache and the offline evaluator."""
import csv
import gzip
import hashlib
import json
import math
from pathlib import Path
import sqlite3

from native import Kernel

DAY = 86400
NAMES = ["30 days", "60 days", "90 days", "180 days", "365 days", "Lean", "Reserve", "Deployed"]
BASE, LIVE = 2, 7
STAGES = ["Shadow", "Canary", "Active"]
REASONS = {
    -5: "Retention cycle exceeded a cost limit",
    -4: "Weekly extra load or storage exceeded the limit",
    -3: "Invalid controller state",
    -2: "Challenger exceeded a cost limit",
    -1: "Deployed leases exceeded a cost limit",
    0: "No qualifying improvement",
    1: "First qualifying window",
    2: "Two wins · admit 10% of keys",
    3: "Canary passed · activate",
    4: "Continue monitoring",
    5: "Cooldown",
    6: "Collecting more history",
    7: "Calibrated policy within limits",
}
COLUMNS = ", ".join(f"d{i} REAL NOT NULL" for i in range(8))
# On a miss the kernel records the entire new lease. Subtract the unelapsed
# part of each object's final lease to get exposure to this exact instant.
TAILS = ", ".join(
    f"total(size*max(d{i}-:day,0)), total(max(d{i}-:day,0)), "
    f"total(size*(d{i}>:day)), total(d{i}>:day)" for i in range(8)
)


def connect(path):
    db = sqlite3.connect(path, check_same_thread=False, timeout=10)
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA journal_mode=WAL")
    db.execute("PRAGMA synchronous=FULL")
    db.execute("PRAGMA foreign_keys=ON")
    db.executescript(f"""
        CREATE TABLE IF NOT EXISTS atlas(id INTEGER PRIMARY KEY CHECK(id=1), state TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS demand(
            key TEXT PRIMARY KEY, size INTEGER NOT NULL, cost REAL NOT NULL,
            history TEXT NOT NULL, {COLUMNS}, policy INTEGER, reason TEXT);
        CREATE INDEX IF NOT EXISTS demand_expiry ON demand(d7);
        CREATE TABLE IF NOT EXISTS journal(id INTEGER PRIMARY KEY, day REAL, kind TEXT, body TEXT);
        CREATE TABLE IF NOT EXISTS payload(
            key TEXT PRIMARY KEY REFERENCES demand(key), digest TEXT NOT NULL,
            data BLOB, reclaim REAL NOT NULL);
        CREATE INDEX IF NOT EXISTS payload_reclaim ON payload(reclaim) WHERE data IS NOT NULL;
        CREATE TABLE IF NOT EXISTS ranks(
            key TEXT PRIMARY KEY REFERENCES payload(key), priority REAL NOT NULL);
        CREATE INDEX IF NOT EXISTS by_priority ON ranks(priority, key);
    """)
    return db


def bucket(key):
    return int.from_bytes(hashlib.sha256(key.encode()).digest()[:8], "big") % 100


def initial():
    return dict(version=1, first=None, last=0, requests=0, events=0, totals=[0] * 32,
                previous=[0] * 32, control=[0, BASE, 0, 0], generation=0, paused=False,
                opened=None, windows=0, rows=0, pilot=0, trial_due=[], physical=0, restored=0, reclaimed=0,
                hits=0, puts=0, misses=0, renders=0, render_ms=0.0)


def change(new, old):
    return round(100 * (1 - new / old), 2) if old else None


def validate(day, key, size, cost, count):
    if not isinstance(key, str) or not 1 <= len(key.encode()) <= 512 or not key.strip():
        raise ValueError("invalid key")
    if type(size) is not int or not 1 <= size <= 2**40:
        raise ValueError("bytes must be a positive integer up to 1 TiB")
    if type(count) is not int or not 1 <= count <= 10**9:
        raise ValueError("invalid request count")
    if type(cost) not in (int, float) or not 0 < cost <= 3600000:
        raise ValueError("cost_ms must be positive and at most one hour")
    if not 0 <= day <= 10000000:
        raise ValueError("timestamp out of range")


class Ledger:
    def __init__(self, db, kernel=None):
        self.db = db
        self.kernel = kernel or Kernel()
        self.reload()

    def reload(self):
        row = self.db.execute("SELECT state FROM atlas WHERE id=1").fetchone()
        self.s = json.loads(row[0]) if row else initial()
        if self.s["version"] != 1:
            raise ValueError("unsupported Atlas database")
        stage, track, streak, cooldown = self.s["control"]
        if (stage not in (0, 1, 2) or track not in (2, 5, 6) or (stage and track == 2)
                or streak not in (0, 1) or not 0 <= cooldown <= 2):
            raise ValueError("invalid saved controller state")

    def save(self):
        self.db.execute("INSERT OR REPLACE INTO atlas VALUES (1,?)",
                        (json.dumps(self.s, allow_nan=False, separators=(",", ":")),))

    def configure(self, profile, now):
        if profile is None:
            return
        track = verify_profile(profile, self.kernel)
        s = self.s
        if profile["until"] > now * DAY:
            raise ValueError("calibration must end before the first evaluated request")
        if s.get("calibration") == profile["id"]:
            return
        if s["events"] or s.get("calibration") or s["paused"]:
            raise ValueError("calibration requires a fresh, unpaused database")
        s.update(calibration=profile["id"], calibrated=True, generation=1,
                 control=[2, track, 0, 0])
        self.record(now, "calibration", stage="Active", policy=NAMES[track],
                    generation=1, reason="Approved historical profile " + profile["id"][:12])

    def record(self, day, kind, **values):
        self.db.execute("INSERT INTO journal(day,kind,body) VALUES (?,?,?)",
                        (day, kind, json.dumps(values, allow_nan=False)))

    def log(self, limit=100):
        return [dict(day=day, kind=kind, **json.loads(body))
                for day, kind, body in self.db.execute(
                    "SELECT day,kind,body FROM journal ORDER BY id DESC LIMIT ?", (limit,))]

    def exposure(self, day):
        tail = self.db.execute("SELECT " + TAILS + " FROM demand", {"day": day}).fetchone()
        actual = self.s["totals"].copy()
        for j in range(0, 32, 4):
            actual[j + 2] = max(0, actual[j + 2] - tail[j])
            actual[j + 3] = max(0, actual[j + 3] - tail[j + 1])
        return actual, tail

    def review(self, day):
        s = self.s
        if s["opened"] is None or day - s["opened"] < 7 or s["rows"] < 128:
            return
        current, _ = self.exposure(day)
        window = [max(0, round(a - b, 5)) for a, b in zip(current, s["previous"])]
        old = s["control"]
        eligible = int(day - s["first"] >= 30 and window[8] >= 32)
        # A new lease cannot reveal the cost of an early expiry on its first
        # day. Wait for three distinct canary deadlines to mature before rollout.
        due = s.setdefault("trial_due", [])
        matured = sum(t <= day for t in due)
        if s.get("calibrated"):
            cycle = window.copy()
            start = s["opened"]
            for (body,) in self.db.execute(
                    "SELECT body FROM journal WHERE kind='review' ORDER BY id DESC LIMIT 13"):
                if day - start >= 90:
                    break
                prior = json.loads(body)
                start -= prior["days"]
                cycle = [x+y for x, y in zip(cycle, (v for row in prior["deltas"] for v in row))]
            reason = self.kernel.guard(window + [s["window_requests"], s["window_work"]],
                                       cycle + [day - s["first"]])
            if reason < 0:
                result = [0, BASE, 0, 2, reason]
                s["calibrated"] = False
            else:
                result = [2, old[1], 0, 0, reason]
        else:
            result = self.kernel.review(old + [eligible, matured], window)
        stage, track, _, _, reason = result
        if s["paused"]:
            result = [0, BASE, 0, 0, 0]
            stage, track = 0, BASE
        if old[0] != stage:
            s["generation"] += 1
            s["trial_due"] = []
        s["control"] = result[:4]
        self.record(day, "review", stage=STAGES[stage], policy=NAMES[track],
                    reason="Operator hold" if s["paused"] else REASONS[reason],
                    rollback=not s["paused"] and reason < 0, generation=s["generation"],
                    rows=s["rows"], canary_fills=s["pilot"], matured=matured, days=day - s["opened"],
                    deltas=[window[j:j + 4] for j in range(0, 32, 4)])
        s.update(opened=day, rows=0, pilot=0, previous=current, windows=s["windows"] + 1)
        if "calibration" in s:
            s.update(window_requests=0, window_work=0)

    def hold(self, day, paused):
        if paused == self.s["paused"]:
            return
        current, _ = self.exposure(day)
        s = self.s
        if "calibration" in s:
            s["calibrated"] = False
        s.update(control=[0, BASE, 0, 0], generation=s["generation"] + 1,
                 paused=paused, rows=0, pilot=0, trial_due=[], opened=day, previous=current)
        self.record(day, "operator", stage="Hold" if paused else "Shadow", policy=NAMES[BASE],
                    generation=s["generation"], reason="Pin new leases" if paused else "Relearn")

    def observe(self, day, key, size, cost, count=1, pressure=0.0):
        validate(day, key, size, cost, count)
        s = self.s
        if day < s["last"]:
            raise ValueError("events must be in chronological order")
        row = self.db.execute("SELECT * FROM demand WHERE key=?", (key,)).fetchone()
        if row and size != row["size"]:
            raise ValueError("immutable key changed size, use a versioned key")
        if s["first"] is None:
            s.update(first=day, opened=day)
        self.review(day)
        stage, track = s["control"][:2]
        selected = self.kernel.assign(stage, track, bucket(key), int(s["paused"]))
        prior = json.loads(row["history"]) + list(row[4:12]) if row else [0] * 13
        result = self.kernel.step([day, size, cost, count, selected, pressure], prior, s["totals"])
        is_fill = prior[12] <= day
        if is_fill and stage == 1 and selected != BASE:
            s["pilot"] += 1
            s["trial_due"] = sorted(s["trial_due"] + [result[12]])[:3]
        deadline = result[12]
        if is_fill or deadline > prior[12]:
            length = round(deadline - day)
            if not 7 <= length <= 365:
                raise RuntimeError("invalid lease")
            policy = selected
            reason = "90 days" if selected == BASE else f"{NAMES[selected]} · {length}d"
        else:
            policy, reason = row["policy"], row["reason"]
        self.db.execute("""
            INSERT INTO demand VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)
            ON CONFLICT(key) DO UPDATE SET cost=excluded.cost, history=excluded.history,
            d0=excluded.d0,d1=excluded.d1,d2=excluded.d2,d3=excluded.d3,d4=excluded.d4,
            d5=excluded.d5,d6=excluded.d6,d7=excluded.d7,policy=excluded.policy,reason=excluded.reason
        """, (key, size, cost, json.dumps(result[:5]), *result[5:13], policy, reason))
        s.update(totals=result[13:45], last=day, requests=s["requests"] + count,
                 events=s["events"] + 1, rows=s["rows"] + 1)
        if s.get("calibrated"):
            s["window_requests"] = s.get("window_requests", 0) + count
            s["window_work"] = s.get("window_work", 0) + count * cost
        return dict(key=key, expires=deadline, bytes=size, fill=is_fill, policy=NAMES[policy],
                    lease=reason, lean_days=int(result[45]), reserve_days=int(result[46]),
                    requests=int(result[4]), generation=s["generation"])

    def report(self, day):
        s = self.s
        day = max(s["last"], day)
        elapsed = day - s["first"] if s["first"] is not None else 0
        stage, track, streak, cooldown = s["control"]
        actual, tail = self.exposure(day)
        tracks = []
        for i, label in enumerate(NAMES):
            j = i * 4
            fills, work, space, keys = actual[j:j + 4]
            tracks.append(dict(name=label, fills=int(fills), work_ms=round(work, 3),
                               byte_days=round(space, 4), object_days=round(keys, 5),
                               bytes_now=int(tail[j + 2]), keys_now=int(tail[j + 3]),
                               mean_bytes=round(space / elapsed) if elapsed else None,
                               saved_pct=change(space, actual[10]),
                               hits=s["requests"] - int(fills)))
        counts = {k: v for k, v in s.items() if k not in ("totals", "previous", "control")}
        return dict(**counts, as_of=day, elapsed_days=elapsed, tracks=tracks,
                    stage="Hold" if s["paused"] else STAGES[stage], current=NAMES[track],
                    streak=streak, cooldown=cooldown, journal=self.log(),
                    keys=self.db.execute("SELECT count(*) FROM demand").fetchone()[0])


def observations(path):
    opener = gzip.open if Path(path).suffix == ".gz" else open
    with opener(path, "rt", encoding="utf-8-sig", newline="") as f:
        reader = csv.DictReader(f)
        if reader.fieldnames not in (["timestamp", "key", "bytes", "cost_ms", "count"],
                                    ["timestamp", "key", "bytes", "cost_ms"]):
            raise ValueError("expected timestamp,key,bytes,cost_ms[,count]")
        last = 0
        for row in reader:
            try:
                if None in row or None in row.values():
                    raise ValueError("incomplete or extra fields")
                day = float(row["timestamp"]) / DAY
                if not last <= day <= 10000000:
                    raise ValueError("events must be in chronological order")
                last = day
                yield day, row["key"], int(row["bytes"]), float(row["cost_ms"]), int(row.get("count", 1))
            except (OverflowError, ValueError) as error:
                raise ValueError(f"line {reader.line_num} · {error}") from error


def profile_id(profile):
    fields = {k: v for k, v in profile.items() if k != "id"}
    return hashlib.sha256(json.dumps(fields, sort_keys=True, allow_nan=False).encode()).hexdigest()


def verify_profile(profile, kernel):
    if (not isinstance(profile, dict) or profile.get("version") != 2
            or type(profile.get("until")) not in (float, int)
            or not 0 < profile["until"] <= DAY * 10000000
            or profile.get("id") != profile_id(profile)):
        raise ValueError("invalid calibration profile or checksum")
    groups = profile.get("groups")
    if (type(groups) is not list or len(groups) != 2 or any(
            type(row) is not list or len(row) != 33 or any(
                type(n) not in (int, float) or not math.isfinite(n) or n < 0 for n in row)
            for row in groups)):
        raise ValueError("invalid calibration evidence")
    track = kernel.calibrate(*groups)
    if track not in (5, 6) or profile.get("policy") != NAMES[track]:
        raise ValueError("no matching qualifying policy in both cohorts")
    return track


def calibrate(path, until):
    from contextlib import ExitStack, closing
    with ExitStack() as stack:
        kernel = Kernel()
        groups = [Ledger(stack.enter_context(closing(connect(":memory:"))), kernel) for _ in range(2)]
        for day, key, size, cost, count in observations(path):
            idx = hashlib.sha256(key.encode()).digest()[-1] % 2
            groups[idx].observe(day, key, size, cost, count)
        end = until / DAY
        scores = []
        for group in groups:
            s = group.s
            if not s["events"] or not s["last"] < end <= s["last"] + 1:
                raise ValueError("cutoff must follow both cohorts' last request by at most one day")
            # Require real coverage so long gaps cannot pass as training data.
            if s["windows"] < 12:
                raise ValueError("at least 12 reviews required per cohort")
            totals, _ = group.exposure(end)
            scores.append(totals + [end - s["first"]])
        track = kernel.calibrate(*scores)
        profile = dict(version=2, until=until, policy=NAMES[track], groups=scores)
        profile["id"] = profile_id(profile)
        verify_profile(profile, kernel)
        return profile


def replay(path, until=None, profile=None):
    db = connect(":memory:")
    try:
        ledger = Ledger(db)
        for event in observations(path):
            if not ledger.s["events"]:
                ledger.configure(profile, event[0])
            ledger.observe(*event)
        if not ledger.s["events"]:
            raise ValueError("empty trace")
        end = until / DAY if until is not None else ledger.s["last"]
        if not math.isfinite(end) or not ledger.s["last"] <= end <= 10000000:
            raise ValueError("invalid end timestamp")
        return ledger.report(end)
    finally:
        db.close()
