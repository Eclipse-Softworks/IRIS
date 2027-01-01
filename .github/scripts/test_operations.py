"""Exercise monitoring, backend comparisons and release packaging offline."""
from datetime import datetime, timezone
import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch
from zipfile import ZipFile

import yaml

from pupil import health, health_markdown
import runtime_soak
from runtime_soak import evaluate
from release_inventory import collect, installer_table, TARGETS, INSTALLERS

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import iris_diff_runner as parity


class Monitoring(unittest.TestCase):
    def setUp(self):
        self.now = datetime(2026, 12, 1, tzinfo=timezone.utc)
        self.runs = {name: [dict(id=i, status="completed", conclusion="success",
                                 head_sha="a"*40, created_at=self.now.isoformat())]
                     for i, name in enumerate(["ci", "nightly", "runtime-soak", "release"], 1)}

    def request(self, method, path):
        self.assertEqual(method, "GET")
        if path == "repos/org/iris":
            return {"default_branch": "master"}
        if path.endswith("/commits/master"):
            return {"sha": "a"*40}
        if "/jobs?" in path:
            return {"jobs": [dict(id=77, name="Linux", conclusion="failure",
                                  steps=[dict(name="Install", conclusion="failure")])]}
        if "/check-runs/" in path:
            return []
        name = path.split("/workflows/")[1].split(".yml")[0]
        return {"workflow_runs": self.runs[name]}

    def report(self):
        return health("org/iris", self.request, self.now)

    def test_current(self):
        self.assertTrue(self.report()["healthy"])
        self.runs["release"] = []
        self.assertTrue(self.report()["healthy"])

    def test_missing_stale_or_wrong_head(self):
        for name in ("nightly", "runtime-soak", "ci"):
            with self.subTest(name=name):
                run = self.runs[name].pop()
                self.assertFalse(self.report()["healthy"])
                self.runs[name].append(dict(run, created_at="2026-11-01T00:00:00Z", head_sha="b"*40))
                self.assertFalse(self.report()["healthy"])
                self.assertIn("stale", health_markdown(self.report()))
                self.runs[name] = [run]

    def test_branch_checks_only_manual_runs_at_current_head(self):
        def request(method, path):
            if path.endswith("/commits/devops%2Fpupil"):
                return {"sha": "a"*40}
            if "/workflows/" in path:
                self.assertIn("event=workflow_dispatch", path)
                self.assertIn("branch=devops%2Fpupil", path)
            return self.request(method, path)

        def report():
            return health("org/iris", request, self.now, branch="devops/pupil")

        self.assertTrue(report()["healthy"])
        self.runs["runtime-soak"][0]["head_sha"] = "b"*40
        self.assertFalse(report()["healthy"])
        self.assertIn("stale", health_markdown(report()))
        self.runs["runtime-soak"][0]["head_sha"] = "a"*40
        self.runs["release"] = []
        self.assertFalse(report()["healthy"])
        self.assertEqual(report()["lanes"][-1]["state"], "missing")

    def test_full_default_branch_soak_can_recover_a_fresh_failed_schedule(self):
        scheduled = self.runs["runtime-soak"][0]
        scheduled.update(conclusion="failure", created_at="2026-11-29T00:00:00Z")
        manual = dict(id=42, head_branch="master", head_sha="b"*40, conclusion="success",
                      created_at="2026-11-30T00:00:00Z")
        hosts = ("linux-x64", "linux-arm64", "windows-x64", "macos-arm64")
        artifacts = [dict(id=i, name="runtime-soak-"+host, size_in_bytes=1200, expired=False)
                     for i, host in enumerate(hosts, 1)]
        report = dict(commit=manual["head_sha"], requested_ms=7200000,
                      elapsed_ms=7200015, passed=True)
        last = report

        def request(method, path):
            self.assertEqual(method, "GET")
            if "runtime-soak.yml/runs?event=workflow_dispatch" in path:
                self.assertIn("branch=master", path)
                return {"workflow_runs": [manual]}
            if "/runs/42/artifacts" in path:
                return {"artifacts": artifacts}
            if path.endswith("/zip"):
                if last is None:
                    return b"truncated"
                data = io.BytesIO()
                with ZipFile(data, "w") as archive:
                    payload = last if path.endswith("/4/zip") else report
                    archive.writestr("runtime-soak.json", json.dumps(payload))
                return data.getvalue()
            return self.request(method, path)

        def check():
            return health("org/iris", request, self.now)

        recovered = check()
        self.assertTrue(recovered["healthy"])
        lane = recovered["lanes"][2]
        self.assertEqual(lane["sha"], manual["head_sha"])
        self.assertTrue(lane["url"].endswith("/42"))
        self.assertTrue(lane["recovered_from"].endswith("/3"))
        self.assertIn("recovered", health_markdown(recovered))
        for change in (dict(requested_ms=15000), dict(elapsed_ms=3000),
                       dict(commit="c"*40), dict(passed=False)):
            last = dict(report, **change)
            self.assertFalse(check()["healthy"], change)
        last = None
        self.assertIn("/runs/3/job/77", health_markdown(check()))
        last = report
        for change in (dict(head_branch="other"), dict(conclusion="failure"),
                       dict(created_at="2026-11-28T00:00:00Z")):
            with patch.dict(manual, change):
                self.assertFalse(check()["healthy"], change)
        with patch.dict(self.runs["ci"][0], {"status": "pending", "conclusion": None}):
            self.assertFalse(check()["healthy"])
        with patch.dict(artifacts[0], {"size_in_bytes": 2**24}):
            self.assertFalse(check()["healthy"])
        with patch.dict(scheduled, {"created_at": "2026-11-01T00:00:00Z"}):
            self.assertFalse(check()["healthy"])
        with patch.dict(scheduled, {"conclusion": None, "status": "in_progress"}):
            self.assertFalse(check()["healthy"])
        with patch.dict(artifacts[-1], {"expired": True}):
            self.assertFalse(check()["healthy"])
        artifacts.pop()
        self.assertFalse(check()["healthy"])
        self.runs["runtime-soak"].clear()
        self.assertFalse(check()["healthy"])

    def test_failed_release(self):
        self.runs["release"][0]["conclusion"] = "failure"
        report = self.report()
        self.assertFalse(report["healthy"])
        self.assertIn("Install", health_markdown(report))
        self.assertIn("/runs/4/job/77", health_markdown(report))


class RuntimeSoak(unittest.TestCase):
    def test_soak_verifier_uses_the_native_clock(self):
        # Run 53185180813 on macOS. The child reached two hours while
        # Python's monotonic clock measured 318 ms less on a different clock.
        def finish(*args, stdout, **kwargs):
            stdout.write(b"soak_ms=7200000, iterations=22180796046\nruntime soak: ok\n")
            return subprocess.CompletedProcess(args, 0)

        with tempfile.TemporaryDirectory() as folder, \
                patch.object(sys, "argv", ["soak", "binary", folder, "--duration", "7200000"]), \
                patch.object(runtime_soak, "time") as clocks, \
                patch.object(runtime_soak, "os", SimpleNamespace(name="posix", environ={})), \
                patch.object(runtime_soak.subprocess, "run", finish):
            clocks.monotonic.side_effect = [0, 7199.682]
            clocks.clock_gettime_ns.side_effect = [0, 7200000000000]
            runtime_soak.main()
            report = json.loads((Path(folder) / "runtime-soak.json").read_text())
            self.assertEqual(report["elapsed_ms"], 7200000)
            self.assertTrue(report["passed"])
            clocks.clock_gettime_ns.assert_called_with(clocks.CLOCK_MONOTONIC)
            self.assertFalse(evaluate("soak_ms=7200000, iterations=1\nruntime soak: ok\n",
                                      0, 7200000, 7199682)["passed"])

    def test_progress_and_completion_are_required(self):
        line = "soak_ms=250, iterations=123\n"
        ok = "runtime soak: ok\n"
        self.assertTrue(evaluate(line+ok, 0, 1000, 1001)["passed"])
        for output, code, elapsed in ((line, 0, 1000), (ok, 0, 1000), (line+ok, 124, 1000),
                                      (line+line+ok, 0, 1000), (line+ok, 0, 400)):
            self.assertFalse(evaluate(output, code, 1000, elapsed)["passed"])


class Backends(unittest.TestCase):
    def test_trailing_numbers_are_output(self):
        self.assertTrue(parity.equivalent("1\r\n0\r\n0\r\n", "1\n0\n"))
        self.assertFalse(parity.equivalent("1\n0\n", "2\n"))
        self.assertFalse(parity.equivalent("1\n", "1\n"))

    def test_matching_failures_are_not_agreement(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(parity, "run", return_value=(1, "")):
            self.assertFalse(parity.compare("iris", "bad.iris", Path(tmp))["passed"])


class Release(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.out = self.root / "release"
        for target in TARGETS:
            for label in ("", "-lightweight"):
                group = target + label
                folder = self.root / group
                folder.mkdir()
                exe = ".exe" if "windows" in group else ""
                entries = {"LICENSE": b"license", "LLVM_VERSION": b"23\n", "bin/iris"+exe: b"binary"}
                if not label:
                    entries["toolchain/llvm/bin/clang"+exe] = b"tool"
                name = "iris-v1.0-" + group
                if exe:
                    with ZipFile(folder / (name+".zip"), "w") as archive:
                        for key, data in entries.items():
                            archive.writestr(key, data)
                else:
                    with tarfile.open(folder / (name+".tar.gz"), "w:gz") as archive:
                        for key, data in entries.items():
                            info = tarfile.TarInfo("./"+key)
                            info.size = len(data)
                            archive.addfile(info, io.BytesIO(data))
        for group, extension in INSTALLERS.items():
            folder = self.root / group
            folder.mkdir()
            path = folder / (group+extension)
            if group == "vsix":
                with ZipFile(path, "w") as vsix:
                    vsix.writestr("extension/package.json", '{"name":"iris-lang","version":"1.0.0"}')
            else:
                path.write_bytes(b"package")

    def inventory(self, llvm="23"):
        return collect(self.root, self.out, "v1.0", llvm, "a"*40)

    def test_intel_llvm_packages_are_pinned(self):
        root = Path(__file__).resolve().parents[2]
        llvm = (root/"LLVM_VERSION").read_text().strip()
        entries = (root/"packaging/llvm-osx-64.lock").read_text().splitlines()
        urls = [line for line in entries if line and not line.startswith("#")]
        self.assertEqual(urls.pop(0), "@EXPLICIT")
        for url in urls:
            self.assertRegex(url, r"^https://conda[.]anaconda[.]org/conda-forge/(osx-64|noarch)/[^/]+#[a-f0-9]{64}$")
        for name in ("clang-"+llvm.split(".")[0], "lld", "llvm-tools", "llvm-openmp"):
            self.assertTrue(any(f"/{name}-{llvm}-" in url for url in urls))

    def test_workflow_matrix_matches_inventory(self):
        workflow = Path(__file__).resolve().parents[1] / "workflows/release.yml"
        jobs = yaml.load(workflow.read_text(encoding="utf8"), Loader=yaml.BaseLoader)["jobs"]
        def matrix(job):
            return jobs[job]["strategy"]["matrix"]["include"]
        self.assertEqual({x["target"] for x in matrix("build")}, set(TARGETS))
        self.assertEqual({"installer-"+x["installer"] for x in matrix("installers")}, INSTALLERS.keys()-{"vsix"})
        self.assertIn("release_inventory.py", str(jobs["release"]["steps"]))

    def test_checksums_and_manifest(self):
        (self.root / "unrelated-ci-artifact.zip").write_bytes(b"unrelated")
        self.assertEqual(len(self.inventory()["assets"]), 24)
        sums = (self.out / "SHA256SUMS.txt").read_text().splitlines()
        self.assertEqual(len(sums), 25)
        for row in sums:
            digest, name = row.split()
            self.assertEqual(digest, hashlib.sha256((self.out/name).read_bytes()).hexdigest())

    def test_release_notes_use_actual_names(self):
        report = self.inventory()
        table = list(installer_table(report))
        self.assertEqual(len(table), 11)
        for group in INSTALLERS.keys()-{"vsix"}:
            self.assertIn(report["assets"][group]["name"], "\n".join(table))

    def test_missing_archive(self):
        next((self.root/TARGETS[0]).iterdir()).unlink()
        with self.assertRaisesRegex(ValueError, "expected one archive"):
            self.inventory()

    def test_duplicate_installer(self):
        one, two = [next((self.root/f"installer-windows-{cpu}-portable").iterdir())
                    for cpu in ("x64", "arm64")]
        two.rename(two.with_name(one.name))
        with self.assertRaisesRegex(ValueError, "duplicate asset"):
            self.inventory()

    def test_mismatched_llvm(self):
        with self.assertRaisesRegex(ValueError, "LLVM_VERSION"):
            self.inventory("99")

    def test_missing_clang(self):
        path = next((self.root/"aarch64-pc-windows-msvc").iterdir())
        with ZipFile(path, "w") as archive:
            archive.writestr("bin/iris.exe", b"binary")
        with self.assertRaisesRegex(ValueError, "clang.exe"):
            self.inventory()
