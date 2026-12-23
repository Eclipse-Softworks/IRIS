"""Safeguards for failed-job retries and parallel Cargo coverage."""
import contextlib
import io
from pathlib import Path
import unittest
from unittest.mock import Mock

import yaml

from platform_tests import commands, partition
from pupil import Failure, retry_branch


class Retry(unittest.TestCase):
    def setUp(self):
        self.request = Mock(return_value={"sha": "a"*40})
        self.report = dict(repository="team/iris", branch="devops/pupil", sha="a"*40, lanes=[
            dict(name=str(i), state=state, sha="a"*40, url=f"https://github.com/team/iris/actions/runs/{i}")
            for i, state in enumerate(("success", "in_progress", "failure", "cancelled",
                                        "timed_out", "queued", "missing", "failure", "failure"))])
        self.report["lanes"][-1]["sha"] = "b"*40
        self.report["lanes"][-2]["stale"] = True

    def run_retry(self, dry=False):
        with contextlib.redirect_stdout(io.StringIO()):
            retry_branch(self.report, self.request, dry)

    def test_only_failed_jobs_at_current_revision(self):
        self.run_retry()
        writes = [c.args[1] for c in self.request.call_args_list if c.args[0] == "POST"]
        self.assertEqual(writes, [f"repos/team/iris/actions/runs/{i}/rerun-failed-jobs" for i in (2, 3, 4)])

    def test_dry_run_is_read_only(self):
        self.run_retry(True)
        self.request.assert_not_called()

    def test_push_during_retry_stops_submissions(self):
        self.request.return_value = {"sha": "b"*40}
        with self.assertRaises(Failure):
            self.run_retry()
        self.request.assert_called_once_with("GET", "repos/team/iris/commits/devops%2Fpupil")


class Platform(unittest.TestCase):
    def test_matrix_covers_each_target_once(self):
        ci = Path(__file__).resolve().parents[1]/"workflows/ci.yml"
        job = yaml.load(ci.read_text(encoding="utf8"), Loader=yaml.BaseLoader)["jobs"]["test"]
        matrix = job["strategy"]["matrix"]["include"]
        names = ["iris_corpus", "examples_showcase", "app_bundle", "stdlib", "coverage_matrix",
                 *[f"test_{i}" for i in range(240)]]
        targets = [dict(name=name, kind=["test"], test=True) for name in names]
        targets.append(dict(name="demo", kind=["example"], test=False))
        meta = dict(workspace_default_members=["root"], packages=[
            dict(id="root", manifest_path="Cargo.toml", targets=targets)])
        for triple, count in [("x86_64-apple-darwin", 3), ("x86_64-pc-windows-msvc", 2)]:
            rows = [row for row in matrix if row["target"] == triple]
            self.assertEqual(len(rows), count)
            plan = [cmd for row in rows for cmd in
                    commands(triple, int(row["part"]), int(row["total"]), meta)]
            actual = [cmd[i+1] for cmd in plan for i, flag in enumerate(cmd) if flag == "--test"]
            self.assertCountEqual(actual, names)
            for flag in ("--doc", "--examples", "--lib", "--bins"):
                self.assertEqual(sum(flag in cmd for cmd in plan), 1)
            self.assertEqual(partition(names, count), partition(list(reversed(names)), count))

    def test_unsharded_runs_plain_cargo(self):
        plan = commands("linux", 1, 1, None)
        self.assertEqual(len(plan), 1)
        self.assertIn("--no-fail-fast", plan[0])
        self.assertNotIn("--test", plan[0])
        with self.assertRaises(ValueError):
            commands("mac", 4, 3, None)
