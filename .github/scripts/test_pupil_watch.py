"""Tests of what Pupil does by itself. No GitHub credentials or writes."""
from copy import deepcopy
from pathlib import Path
import unittest
from urllib.parse import parse_qs, urlsplit

import yaml

from pupil import GATE, Failure
from pupil_watch import ANSWERS, AREAS, GREETING, MARK, Watch, areas

LOST = "The job was not acquired by Runner of type hosted even after multiple attempts"
ROOT = Path(__file__).resolve().parents[2]


class Repo(unittest.TestCase):
    """GitHub as a pull request of a guest sees it: one CI run, its jobs and the comments."""

    def setUp(self):
        self.run = dict(id=117, run_attempt=1, status="completed", conclusion="failure", event="pull_request",
                        path=".github/workflows/ci.yml", head_sha="a" * 40, head_branch="work",
                        head_repository=dict(id=24, owner={"login": "guest"}))
        self.jobs = [dict(name="Linux", id=1, conclusion="failure",
                          steps=[dict(name="Run tests", conclusion="failure")]),
                     dict(name=GATE, id=9, conclusion="failure", steps=[])]
        self.notes = {1: ["cargo test --test byte_streams"]}
        self.prs = [dict(number=3, base={"ref": "master", "repo": {"default_branch": "master"}},
                         head=dict(sha="a" * 40, repo={"id": 24}), labels=[{"name": "area: compiler"}],
                         author_association="CONTRIBUTOR", user={"type": "User"})]
        self.files = ["src/parser/lexer.rs", "src/parser/parse.rs", "docs/SPEC.md"]
        self.comments = []
        self.writes = []
        self.watch = Watch("team/iris", self.request)

    def request(self, method, endpoint, body=None):
        if method != "GET":
            self.writes.append((method, endpoint, body))
            return {}
        path = urlsplit(endpoint).path
        if path == "repos/team/iris/actions/runs/117":
            return self.run
        if path == "repos/team/iris/actions/runs/117/jobs":
            return {"jobs": self.jobs}
        if path.startswith("repos/team/iris/check-runs/"):
            return [{"message": text} for text in self.notes.get(int(path.split("/")[4]), [])]
        if path == "repos/team/iris/pulls":
            self.assertEqual(parse_qs(urlsplit(endpoint).query)["head"], ["guest:work"])
            return self.prs
        if path == "repos/team/iris/issues/3/comments":
            return self.comments
        if path == "repos/team/iris/pulls/3/files":
            return [{"filename": name} for name in self.files]
        raise AssertionError(endpoint)

    def finish(self, attempt=1):
        self.watch.finished({"workflow_run": {"id": 117, "run_attempt": attempt}})


class Results(Repo):
    def test_failure_is_told_once_and_kept_up_to_date(self):
        self.finish()
        (method, endpoint, body), = self.writes
        self.assertEqual((method, endpoint), ("POST", "repos/team/iris/issues/3/comments"))
        for text in (MARK, "aaaaaaaaaaaa", "Run tests", "cargo test --test byte_streams"):
            self.assertIn(text, body["body"])
        self.assertNotIn(GATE, body["body"])
        self.comments = [dict(id=5, user={"login": "guest"}, body=body["body"]),
                         dict(id=6, user={"login": "github-actions[bot]"}, body=body["body"])]
        self.run["conclusion"] = "success"
        self.finish()
        self.assertEqual(self.writes[1][:2], ("PATCH", "repos/team/iris/issues/comments/6"))
        self.assertIn("passed", self.writes[1][2]["body"])

    def test_success_alone_needs_no_comment(self):
        self.run["conclusion"] = "success"
        self.finish()
        self.assertEqual(self.writes, [])

    def test_lost_machines_are_asked_for_again(self):
        self.jobs[0].update(conclusion="cancelled", steps=[])
        self.notes = {1: [LOST]}
        again = [("POST", "repos/team/iris/actions/runs/117/rerun-failed-jobs", None)]
        for conclusion in ("failure", "cancelled"):
            self.writes.clear()
            self.run["conclusion"] = conclusion
            self.finish()
            self.assertEqual(self.writes, again)
        self.run.update(conclusion="failure", run_attempt=5)
        self.writes.clear()
        self.finish(attempt=5)
        self.assertIn("no machine", self.writes[0][2]["body"])

    def test_a_real_failure_or_a_cancelled_run_is_not_repeated(self):
        self.jobs.append(dict(name="macOS", id=2, conclusion="cancelled", steps=[]))
        self.notes[2] = [LOST]
        self.finish()
        self.assertFalse([w for w in self.writes if "rerun" in w[1]])
        self.writes.clear()
        self.run["conclusion"] = "cancelled"
        self.notes = {}
        self.finish()
        self.assertEqual(self.writes, [])

    def test_only_the_newest_revision_of_the_right_pull_request(self):
        original = deepcopy(self.prs)
        for key, value in (("sha", "b" * 40), ("repo", {"id": 99}), ("repo", None)):
            self.prs = deepcopy(original)
            self.prs[0]["head"][key] = value
            self.finish()
        self.prs = deepcopy(original)
        self.prs[0]["base"]["ref"] = "dev"
        self.finish()
        self.prs = original
        self.finish(attempt=2)  # the event of another attempt
        self.run["event"] = "workflow_dispatch"
        self.finish()
        self.assertEqual(self.writes, [])

    def test_missing_notes_do_not_stop_the_report(self):
        def request(method, endpoint, body=None):
            if "/check-runs/" in endpoint:
                raise Failure("no permission")
            return self.request(method, endpoint, body)
        self.watch.request = request
        self.finish()
        self.assertIn("Run tests", self.writes[0][2]["body"])


class Sorting(Repo):
    """A pull request gets labels and a welcome when a CI run of it ends."""

    def setUp(self):
        super().setUp()
        self.run["conclusion"] = "success"
        self.prs[0].update(labels=[{"name": "dependencies"}], author_association="FIRST_TIME_CONTRIBUTOR")

    def test_welcome_and_labels_once(self):
        self.finish()
        self.assertEqual(self.writes[0], ("POST", "repos/team/iris/issues/3/labels",
                                          {"labels": ["area: compiler", "documentation"]}))
        (method, endpoint, body) = self.writes[1]
        self.assertEqual((method, endpoint), ("POST", "repos/team/iris/issues/3/comments"))
        self.assertTrue(body["body"].startswith(GREETING))
        self.assertIn("first contribution", body["body"])
        # The next run finds both, and nothing more is written.
        self.prs[0]["labels"].append({"name": "documentation"})
        self.comments = [dict(id=8, user={"login": "github-actions[bot]"}, body=body["body"])]
        self.writes.clear()
        self.finish()
        self.assertEqual(self.writes, [])

    def test_no_welcome_for_others_and_bots(self):
        for change in (dict(author_association="CONTRIBUTOR"), dict(user={"type": "Bot"})):
            self.prs[0].update(change)
            self.writes.clear()
            self.finish()
            self.assertEqual([w[1] for w in self.writes], ["repos/team/iris/issues/3/labels"])

    def test_a_run_waiting_for_approval_sorts_too(self):
        self.run["conclusion"] = "action_required"
        self.finish()
        self.assertEqual(len(self.writes), 2)

    def test_not_for_other_workflows_or_an_old_revision(self):
        self.run["path"] = ".github/workflows/nightly.yml"
        self.finish()
        self.run["path"] = ".github/workflows/ci.yml"
        self.prs[0]["head"]["sha"] = "b" * 40
        self.finish()
        self.assertEqual(self.writes, [])


class Areas(unittest.TestCase):
    def setUp(self):
        self.writes = []
        self.files = ["src/parser/lexer.rs", "src/parser/parse.rs", "docs/SPEC.md"]
        self.watch = Watch("team/iris", self.request)

    def request(self, method, endpoint, body=None):
        self.assertNotEqual(method, "GET")
        self.writes.append((endpoint, body))
        return {}

    def test_areas(self):
        for name, label in {
                "src/stdlib/ros2.iris": "area: ros2", "src/runtime/ros2/bridge.cpp": "area: ros2",
                "src/runtime/iris_runtime.c": "area: runtime", "src/stdlib/fs.iris": "area: library",
                "src/lsp/rename.rs": "area: editor", "src/pkg.rs": "area: packages", "src/interp/mod.rs": "area: interpreter",
                "src/evolution/audit.rs": "area: evolution", ".github/workflows/ci.yml": "area: ci",
                "README.md": "documentation", "build.rs": "area: compiler", "src/cli.rs": "area: compiler"}.items():
            self.assertEqual(areas([name]), [label], name)
        self.assertEqual(areas(["tests/a.rs"]), [])
        self.assertEqual(areas(self.files), ["area: compiler", "documentation"])

    def test_every_pattern_fits_a_file_of_the_repository(self):
        import re
        if not (ROOT / "src").exists():
            self.skipTest("only part of the repository is here")
        files = [path.relative_to(ROOT).as_posix() for top in
                 ("src", "crates", "docs", "tools", "scripts", "installer", "registry", "vscode-iris/src", ".github")
                 for path in (ROOT / top).rglob("*") if path.is_file()] + ["build.rs", "build_ros2_bridge.py"]
        for label, pattern in AREAS:
            self.assertTrue(any(re.match(pattern, name) for name in files), label)

    def test_answers_of_the_forms_become_labels(self):
        body = "### System\r\n\r\nLinux ARM64\r\n\r\n### Where does it happen?\r\n\r\nOnly in the interpreter\r\n"
        self.watch.issue({"issue": {"number": 3, "body": body}})
        self.assertEqual(self.writes[0][1], {"labels": ["area: interpreter", "system: linux"]})
        self.writes.clear()
        for body in (None, "It fails on Linux ARM64 for me"):
            self.watch.issue({"issue": {"number": 3, "body": body}})
        self.assertEqual(self.writes, [])
        form = (ROOT / ".github/ISSUE_TEMPLATE/bug.yml").read_text(encoding="utf-8")
        for answer in ANSWERS:
            self.assertIn(answer.replace("- [X] ", "").replace("- [x] ", ""), form)


class Safety(unittest.TestCase):
    def test_no_code_of_a_pull_request_runs(self):
        flow = yaml.load((ROOT / ".github/workflows/pupil-watch.yml").read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        self.assertEqual(flow["permissions"], {})
        names = {yaml.load(path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)["name"]
                 for path in (ROOT / ".github/workflows").glob("*.yml")}
        self.assertLessEqual(set(flow["on"]["workflow_run"]["workflows"]), names)
        self.assertNotIn("Release", flow["on"]["workflow_run"]["workflows"])
        for job in flow["jobs"].values():
            checkout, = [step for step in job["steps"] if "checkout" in step.get("uses", "")]
            self.assertEqual(checkout["with"]["ref"], "${{ github.event.repository.default_branch }}")
            self.assertEqual(checkout["with"]["persist-credentials"], "false")
            self.assertEqual([step["run"] for step in job["steps"] if "run" in step], ["python3 .github/scripts/pupil_watch.py"])
            self.assertNotIn("write", (job["permissions"].get("contents"), job["permissions"].get("id-token")))


if __name__ == "__main__":
    unittest.main()
