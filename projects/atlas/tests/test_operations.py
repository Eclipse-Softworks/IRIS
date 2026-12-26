"""Operational tests against the native engine and disposable stores."""
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import io
import json
from pathlib import Path
import sqlite3
import tempfile
import unittest

from cache import Cache
from native import ROOT
from retention import DAY, profile_id, replay

PROFILE = json.loads((ROOT / "reports/profile.json").read_text(encoding="utf8"))


class Operations(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "test.db"
        self.day = PROFILE["until"] / DAY

    def open(self, **args):
        c = Cache(self.path, clock=lambda: self.day * DAY, **args)
        self.addCleanup(c.close)
        return c

    def test_profile_and_rollback_survive_restart(self):
        c = self.open(advisor=True, profile=PROFILE)
        events = [dict(key=f"key{i}", bytes=512, cost_ms=1) for i in range(160)]
        self.assertEqual(c.advise(events)[0]["policy"], "Lean")
        c.close()
        self.day += 21
        c = self.open(advisor=True, profile=PROFILE)
        self.assertTrue(c.status()["calibrated"])
        c.advise(events)
        self.day += 7
        decisions = c.advise([dict(events[0], key="new"), events[0]])
        self.assertEqual(decisions[0]["policy"], "90 days")
        self.assertEqual(decisions[1]["policy"], "Lean")  # Existing lease is honored.
        self.assertTrue(c.status()["journal"][0]["rollback"])
        c.close()
        c = self.open(advisor=True, profile=PROFILE)
        self.assertFalse(c.status()["calibrated"])
        self.assertEqual(c.status()["stage"], "Shadow")

    def test_profile_checks(self):
        with self.assertRaises(ValueError):
            self.open(profile=dict(PROFILE, policy="Reserve"))
        forged = dict(PROFILE, policy="Reserve")
        forged["id"] = profile_id(forged)
        with self.assertRaises(ValueError):
            self.open(profile=forged)
        with self.assertRaisesRegex(ValueError, "before"):
            replay(ROOT / "reports/earlier.csv.gz", profile=PROFILE)
        c = self.open(profile=PROFILE)
        c.hold(True)
        c.hold(False)
        self.assertFalse(c.status()["calibrated"])
        self.assertEqual(c.status()["stage"], "Shadow")

    def test_pressure_preserves_manual_payloads(self):
        c = self.open(capacity=10)
        c.put("manual", b"1234")
        def generated(key, data, cost=1):
            with c.write() as now:
                return c._serve(now, "thumb-" + key, data, cost, render=True)[1]
        generated("rare", b"abc")
        generated("useful", b"def", 50)
        c.get("thumb-useful")
        self.assertEqual(generated("big", b"1234567")["status"], "bypass")
        self.assertEqual(c.status()["evictions"], 0)
        generated("new", b"ghi")
        self.assertIsNone(c.get("thumb-rare"))
        self.assertEqual(c.get("thumb-useful")[0], b"def")
        self.assertEqual(c.get("manual")[0], b"1234")
        self.assertEqual(c.status()["evictions"], 1)
        self.assertEqual(c.status()["physical"], 10)
        # A physical eviction during a logical lease must allow a real refill.
        self.assertEqual(generated("rare", b"abc")["status"], "stored")
        self.assertEqual(c.get("thumb-rare")[0], b"abc")
        c.close()
        c = self.open(capacity=10)
        self.assertEqual(c.status()["physical"], 10)
        self.assertEqual(c.status()["evictions"], 2)
        self.assertEqual(c.db.execute("SELECT count(*) FROM ranks").fetchone()[0], 2)
        self.day += 93
        c.sweep()
        self.assertEqual(c.db.execute("SELECT count(*) FROM ranks").fetchone()[0], 0)
        self.assertEqual(c.status()["physical"], 0)

    def test_failure_during_eviction_is_atomic(self):
        c = self.open(capacity=3)
        with c.write() as now:
            c._serve(now, "thumb-1", b"old", 1, render=True)
        c.db.execute("CREATE TRIGGER fail BEFORE INSERT ON payload BEGIN SELECT RAISE(ABORT,'stop'); END")
        with self.assertRaises(sqlite3.IntegrityError):
            with c.write() as now:
                c._serve(now, "thumb-2", b"new", 1, render=True)
        self.assertEqual(c.status()["evictions"], 0)
        self.assertEqual(c.get("thumb-1")[0], b"old")

    def test_concurrent_decoders(self):
        c = self.open()
        if not c.renderer:
            self.skipTest("Pillow required")
        from PIL import Image
        raw = io.BytesIO()
        Image.new("RGB", (800, 600), "#889900").save(raw, format="PNG")
        with ThreadPoolExecutor(8) as pool:
            outputs = list(pool.map(lambda _: c.render(320, raw.getvalue())[0], range(24)))
        self.assertEqual(len(set(outputs)), 1)
        self.assertEqual(c.status()["renders"], 1)
        self.assertEqual(c.status()["render_hits"], 23)
        self.assertGreater(c.status()["saved_render_ms"], 0)
        with self.assertRaises(ValueError):
            c.render(320, b"invalid")
        with closing(sqlite3.connect(self.path)) as db:
            self.assertEqual(db.execute("SELECT data FROM payload").fetchone()[0], outputs[0])
