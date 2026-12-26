"""Integration tests use the real native kernel, SQLite, and local HTTP."""
import concurrent.futures
from contextlib import closing
import hashlib
import http.client
import io
import json
from pathlib import Path
import tempfile
import threading
import unittest

from atlas import LocalServer
from cache import Cache, Conflict, Full
from retention import DAY, Ledger, connect, replay


class Policies(unittest.TestCase):
    def setUp(self):
        self.db = connect(":memory:")
        self.addCleanup(self.db.close)
        self.study = Ledger(self.db)

    def test_boundary_accounting_and_no_lookahead(self):
        l = self.study
        first = l.observe(0, "a", 100, 1, 99)
        self.assertEqual(first["lean_days"], 19)
        self.assertEqual(first["reserve_days"], 44)
        l.observe(2, "a", 100, 1)
        # The second visit can extend a lease, but never counts as another fill.
        report = l.report(30)
        self.assertEqual(report["tracks"][0]["keys_now"], 0)
        for row in report["tracks"]:
            self.assertEqual(row["fills"], 1)
            self.assertEqual(row["hits"], 99)
            self.assertEqual(row["byte_days"], 3000)
        l.observe(90, "a", 100, 1)
        report = l.report(91)
        self.assertEqual(report["tracks"][2]["fills"], 2)
        self.assertEqual(report["tracks"][2]["object_days"], 91)
        self.assertEqual(report["tracks"][0]["object_days"], 31)
        self.assertEqual(report["tracks"][5]["fills"], 1)
        self.assertEqual(report["tracks"][5]["byte_days"], 9100)

    def test_independent_fixed_policy_oracle(self):
        import random
        rng = random.Random(19)
        fixed = {d: {} for d in (30, 60, 90, 180, 365)}
        intervals = {d: [] for d in fixed}
        for t in sorted(rng.sample(range(6000), 1000)):
            day = t / 10
            key = rng.randrange(50)
            size, cost = 200 + key, 3 + key
            self.study.observe(day, str(key), size, cost)
            for d, until in fixed.items():
                if until.get(key, -1) <= day:
                    until[key] = day + d
                    intervals[d].append((size, cost, min(600 - day, d)))
        result = self.study.report(600)
        for row, spans in zip(result["tracks"], intervals.values()):
            self.assertEqual(row["fills"], len(spans))
            self.assertEqual(row["work_ms"], sum(c for _, c, _ in spans))
            self.assertAlmostEqual(row["byte_days"], sum(b * d for b, _, d in spans), places=4)

    def test_canary_promotion_rollback_and_cooldown(self):
        for day in range(71):
            for i in range(32):
                self.study.observe(day, f"{day}-{i}", 200, 1)
            if day == 56:
                self.assertEqual(self.study.report(day)["stage"], "Canary")
        self.assertEqual(self.study.report(70)["stage"], "Active")
        # Newly admitted objects from day 50 have expired under Lean but
        # would still be resident under the baseline. Re-use makes Lean lose.
        for i in range(32):
            self.study.observe(71, f"50-{i}", 200, 10)
        for i in range(128):
            self.study.observe(76, f"extra-{i}", 32, 1)
        self.study.observe(77, "restart", 100, 1)
        state = self.study.report(77)
        self.assertEqual(state["stage"], "Shadow")
        self.assertEqual(state["cooldown"], 2)
        self.assertEqual(state["generation"], 3)
        self.assertTrue(state["journal"][0]["rollback"])
        self.assertIn("Canary", [w["stage"] for w in state["journal"]])

    def test_constraints(self):
        l = self.study
        hot = l.observe(0, "heavy", 20, 500)
        cold = l.observe(0, "cheap", 20, 1)
        pressure = l.observe(0, "tight", 20, 1, pressure=1)
        self.assertGreater(hot["lean_days"], cold["lean_days"])
        self.assertLess(pressure["lean_days"], cold["lean_days"])
        for event in [(-1, "x", 1, 1), (2, "x", 0, 1), (1, "x", 1, float("nan")),
                      (1, "cheap", 21, 1), (2, "x", 1, 1, -1)]:
            with self.assertRaises(ValueError):
                l.observe(*event)
        self.assertEqual(l.s["events"], 3)

    def test_csv_replay_rejects_late_rows(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "events.csv"
            header = "timestamp,key,bytes,cost_ms,count\n"
            path.write_text(header + "1,k,50,2,10\n", encoding="utf-8")
            self.assertEqual(replay(path, DAY + 1)["tracks"][2]["byte_days"], 50)
            path.write_text(header + "1,k,50,2,10\n0,k,50,2,2\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "line 3"):
                replay(path)


class Service(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.day = 0
        self.start()

    def start(self):
        self.cache = Cache(self.root / "state.db", clock=lambda: self.day * DAY,
                           capacity=65536, grace=2, source=self.root)
        self.addCleanup(self.cache.close)

    def test_immutable_recovery_hold_sweep(self):
        payload = b"binary\0\xff"
        c = self.cache
        c.put("item", payload)
        c.hold(True)
        with self.assertRaises(Conflict):
            c.put("item", b"changed!")
        c.close()
        self.day = 91
        self.start()
        c = self.cache
        self.assertEqual(c.status()["stage"], "Hold")
        self.assertEqual(c.inventory()["objects"][0]["status"], "Grace")
        self.assertEqual(c.get("item")[1]["status"], "restored")
        c.hold(False)
        self.day = 183
        self.assertIsNone(c.get("item"))
        self.assertEqual(c.sweep(), 1)
        self.assertEqual(c.sweep(), 0)
        self.assertEqual(c.status()["physical"], 0)
        self.assertEqual(c.status()["reclaimed"], len(payload))
        with self.assertRaises(Conflict):
            c.put("item", b"other")
        c.put("item", payload)
        self.assertEqual(c.get("item")[0], payload)

    def test_live_extension_preserves_physical_bytes(self):
        c = self.cache
        with c.write():
            c.ledger.s["control"] = [2, 5, 0, 0]
        before = c.put("sample", b"x")
        self.day = 3
        after = c.get("sample")[1]
        self.assertGreater(after["expires"], before["expires"])
        self.day = 25
        self.assertEqual(c.sweep(), 0)
        self.assertEqual(c.get("sample")[0], b"x")
        self.assertEqual(c.status()["physical"], 1)

    def test_atomic_write_failure_and_capacity(self):
        c = self.cache
        c.db.execute("CREATE TRIGGER reject BEFORE INSERT ON payload BEGIN SELECT RAISE(ABORT,'stop'); END")
        import sqlite3
        with self.assertRaises(sqlite3.IntegrityError):
            c.put("test", b"ok")
        self.assertEqual(c.status()["keys"], 0)
        self.assertEqual(c.status()["events"], 0)
        c.db.execute("DROP TRIGGER reject")
        c.put("full", b"x" * c.capacity)
        with self.assertRaises(Full):
            c.put("other", b"too much")
        self.assertEqual(c.status()["keys"], 1)
        self.assertEqual(c.status()["physical"], c.capacity)

    def test_concurrent_reads(self):
        c = self.cache
        c.put("value", b"immutable")
        with concurrent.futures.ThreadPoolExecutor(8) as executor:
            rows = list(executor.map(lambda _: c.get("value"), range(160)))
        self.assertTrue(all(row[0] == b"immutable" for row in rows))
        self.assertEqual(c.status()["hits"], 160)
        self.assertEqual(c.status()["physical"], 9)

    def test_http(self):
        server = LocalServer(self.cache, port=0)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)

        def call(method, path, status, body=None, **headers):
            with closing(http.client.HTTPConnection(*server.server_address, timeout=5)) as conn:
                conn.request(method, path, body, headers)
                res = conn.getresponse()
                data = res.read()
                self.assertEqual(res.status, status, data)
                return data

        write = {"X-Atlas": "1"}
        call("GET", "/health", 403, Host="invalid.host")
        call("PUT", "/v1/cache/k", 403, b"x")
        call("PUT", "/v1/cache/k", 201, b"123", **write)
        call("PUT", "/v1/cache/k", 409, b"abc", **write)
        call("PUT", "/v1/cache/..", 400, b"123", **write)
        self.assertEqual(call("GET", "/v1/cache/k", 200), b"123")
        call("GET", "/v1/cache/missing", 404)
        call("POST", "/v1/hold", 200, **write)
        self.assertTrue(json.loads(call("GET", "/v1/status", 200))["paused"])
        call("POST", "/v1/resume", 200, **write)
        self.assertIn(b"atlas_requests 2", call("GET", "/metrics", 200))
        self.assertIn(b"Atlas", call("GET", "/", 200))

    def test_advisor_isolation_and_atomic_batch(self):
        path = self.root / "advise.db"
        batch = [{"key": "x", "bytes": 400, "cost_ms": 3}]
        with closing(Cache(path, advisor=True)) as c:
            with self.assertRaises(ValueError):
                c.advise(batch + [{"key": "unexpected"}])
            self.assertEqual(c.status()["events"], 0)
            with self.assertRaises(ValueError):
                c.put("x", b"x")
            server = LocalServer(c, port=0)
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                with closing(http.client.HTTPConnection(*server.server_address, timeout=5)) as conn:
                    conn.request("POST", "/v1/observe", json.dumps(batch * 2), {"X-Atlas": "1"})
                    response = conn.getresponse()
                    self.assertEqual(response.status, 200)
                    a, b = json.load(response)["decisions"]
                    self.assertEqual(a["ttl_seconds"], 90 * DAY)
                    self.assertTrue(a["fill"])
                    self.assertFalse(b["fill"])
            finally:
                server.shutdown()
                thread.join()
                server.server_close()
            self.assertEqual(c.status()["physical"], 0)
            self.assertEqual(c.inventory()["objects"][0]["status"], "Advised")
        with self.assertRaises(ValueError):
            Cache(path)

    def test_real_image(self):
        try:
            from PIL import Image
        except ImportError:
            self.skipTest("Install Pillow to test optional decoding")
        path = self.root / "pic.png"
        Image.new("RGB", (500, 400), (42, 108, 57)).save(path)
        before = hashlib.sha256(path.read_bytes()).digest()
        a, meta = self.cache.thumbnail(160, path.name)
        b, hit = self.cache.thumbnail(160, path.name)
        self.assertEqual(a, b)
        self.assertEqual(hit["status"], "hit")
        self.assertEqual(self.cache.status()["renders"], 1)
        self.assertEqual(Image.open(io.BytesIO(a)).size, (160, 128))
        self.day = 100
        self.assertEqual(self.cache.sweep(), 1)
        self.assertEqual(hashlib.sha256(path.read_bytes()).digest(), before)
        self.assertEqual(self.cache.thumbnail(160, path.name)[1]["key"], meta["key"])
        with self.assertRaises(ValueError):
            self.cache.thumbnail(160, "../pic.png")
