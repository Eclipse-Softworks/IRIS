"""Command and workflow contract tests. No GitHub credentials or writes."""
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import yaml

from pupil import DEQUEUE, ENQUEUE, GATE, QUERY, Failure, Pupil, api


class Commands(unittest.TestCase):
    def setUp(self):
        self.role = "write"
        self.queue = {"id": "queue"}
        self.notes = {}
        self.pr = dict(id="PR_id", author={"login": "guest"}, state="OPEN", headRefOid="a"*40, baseRefName="master",
                       isDraft=False, isInMergeQueue=False, mergeable="MERGEABLE",
                       reviewDecision=None, headRepository={"databaseId": 24}, headRefName="work")
        self.run = dict(id=117, event="pull_request", head_sha="a"*40,
                        path=".github/workflows/ci.yml", head_repository={"id": 24},
                        head_branch="work", pull_requests=[dict(number=3, base={"ref": "master"})],
                        conclusion="success", status="completed")
        self.jobs = [dict(name=GATE, conclusion="success")]
        self.writes = []
        self.bot = Pupil("team/iris", 3, self.request, queue_access=True)
        self.event = dict(action="created", repository={"full_name": "team/iris"}, sender={"id": 1},
                          issue={"number": 3, "pull_request": {}},
                          comment=dict(body="@pupil status", user=dict(id=1, type="User", login="dev")))

    def request(self, method, endpoint, body=None):
        if endpoint == "graphql" and body["query"] == QUERY:
            return {"data": {"repository": {"mergeQueue": self.queue, "pullRequest": self.pr}}}
        if method == "POST":
            self.writes.append((endpoint, body))
            return {}
        if endpoint.endswith("/collaborators/dev/permission"):
            return {"permission": self.role}
        if endpoint.endswith("/collaborators/Guest/permission"):
            return {"permission": "read"}
        if endpoint.startswith("repos/team/iris/check-runs/"):
            return [{"message": text} for text in self.notes.get(int(endpoint.split("/")[4]), [])]
        if endpoint.startswith("repos/team/iris/actions/workflows/ci.yml/runs?"):
            self.assertIn("head_sha=" + self.pr["headRefOid"], endpoint)
            return {"workflow_runs": [self.run]}
        if endpoint.startswith("repos/team/iris/actions/runs/117/jobs?"):
            return {"jobs": self.jobs}
        raise AssertionError(endpoint)

    def command(self, command="r+ aaaaaaaaaaaa"):
        return self.bot.execute("@pupil " + command, "dev")

    def test_single_maintainer_can_enqueue_exact_revision(self):
        self.assertIn("Queued", self.command())
        self.assertEqual(self.writes, [("graphql", dict(query=ENQUEUE, variables=dict(
            id="PR_id", sha=self.pr["headRefOid"])))])
        self.pr["isInMergeQueue"] = True
        self.command()
        self.assertEqual(len(self.writes), 1)
        self.command("r-")
        self.assertEqual(self.writes[-1][1], dict(query=DEQUEUE, variables=dict(id="PR_id")))

    def test_reject_untrusted_and_malformed_commands(self):
        for role in ("read", "triage", "none"):
            self.role = role
            for command in ("r+ aaaaaaaaaaaa", "try", "retry", "r-", "status"):
                self.assertIsNone(self.command(command))
        self.role = "admin"
        for cmd in ("r+", "r+ aaaa", "r+ bbbbbbbbbbbb", "try\nr+", "try; echo x", "try $(date)"):
            self.command(cmd)
        self.assertEqual(self.writes, [])

    def test_pr_requirements(self):
        original = deepcopy(self.pr)
        for key, value in [("reviewDecision", "CHANGES_REQUESTED"), ("reviewDecision", "REVIEW_REQUIRED"),
                           ("mergeable", "UNKNOWN"), ("state", "CLOSED"), ("isDraft", True),
                           ("baseRefName", "dev"), ("headRefOid", "b"*40)]:
            self.pr = dict(original, **{key: value})
            self.command()
        self.assertEqual(self.writes, [])

    def test_reject_stale_unrelated_or_unproven_builds(self):
        original = deepcopy(self.run)
        for key, value in [("head_sha", "c"*40), ("head_repository", {"id": 55}),
                           ("head_branch", "other"), ("event", "push"), ("path", "other.yml"),
                           ("pull_requests", [dict(number=42)]), ("status", "queued"),
                           ("conclusion", "failure")]:
            self.run = dict(original, **{key: value})
            self.command()
        self.run = original
        for jobs in ([], [dict(name=GATE, conclusion="skipped")], self.jobs * 2):
            self.jobs = jobs
            self.command()
        self.assertEqual(self.writes, [])

    def test_no_direct_merge_fallback(self):
        self.bot.queue_access = False
        self.command()
        self.pr["isInMergeQueue"] = True
        self.command("r-")
        self.assertEqual(self.writes, [])

    def test_retry_and_try_only_current_pr_ci(self):
        self.command("retry")
        self.assertEqual(self.writes, [])
        self.run["conclusion"] = "failure"
        self.command("retry")
        self.command("try")
        self.assertEqual([w[0] for w in self.writes],
                         ["repos/team/iris/actions/runs/117/" + op
                          for op in ("rerun-failed-jobs", "rerun")])
        self.run["status"] = "in_progress"
        self.command("try")
        self.assertEqual(len(self.writes), 2)

    def test_why_links_first_failure_without_posting(self):
        self.run["conclusion"] = "failure"
        self.jobs.append(dict(name="Build @someone", id=12, conclusion="failure",
                              steps=[dict(name="Compile", conclusion="failure")]))
        reply = self.command("why")
        self.assertIn("/runs/117/job/12", reply)
        self.assertIn("Compile", reply)
        self.assertNotIn("@someone", reply)
        self.assertFalse(self.writes)

    def test_the_author_may_ask_and_retry(self):
        def guest(command):
            return self.bot.execute("@pupil " + command, "Guest")
        self.assertIn("aaaaaaaaaaaa", guest("status"))
        self.assertIn("status", guest("help"))
        for command in ("try", "r-", "r+ aaaaaaaaaaaa", "test aaaaaaaaaaaa", "health"):
            self.assertIn("Only maintainers", guest(command))
        self.assertEqual(self.writes, [])
        self.run["conclusion"] = "failure"
        guest("retry")
        self.assertEqual(self.writes[0][0], "repos/team/iris/actions/runs/117/rerun-failed-jobs")
        self.run["run_attempt"] = 5
        self.assertIn("ask a maintainer", guest("retry"))
        self.assertEqual(len(self.writes), 1)
        self.pr["author"] = None  # a deleted account
        self.assertIsNone(guest("status"))

    def test_start_checks_of_the_reviewed_revision_only(self):
        self.assertIn("need no approval", self.command("test aaaaaaaaaaaa"))
        self.run["conclusion"] = "action_required"
        self.assertIn("Stale", self.command("test bbbbbbbbbbbb"))
        self.assertIn("maintainer", self.command("why"))
        self.assertEqual(self.writes, [])
        self.assertIn("Started", self.command("test aaaaaaaaaaaa"))
        self.assertEqual(self.writes, [("repos/team/iris/actions/runs/117/approve", None)])

    def test_no_queue_is_said_and_nothing_merged(self):
        self.queue = None
        self.assertIn("no merge queue", self.command())
        self.assertEqual(self.writes, [])

    def test_why_gives_commands_and_names_lost_machines(self):
        self.run["conclusion"] = "failure"
        failed = [dict(name="Run tests", conclusion="failure")]
        self.jobs = [dict(name="Linux", id=1, conclusion="failure", steps=failed),
                     dict(name="Windows", id=2, conclusion="failure", steps=failed),
                     dict(name="macOS", id=3, conclusion="cancelled", steps=[]),
                     dict(name=GATE, id=4, conclusion="failure", steps=failed)]
        self.notes = {1: ["cargo test --test byte_streams", "cargo test --test x; rm -rf /", "@everyone"],
                      2: ["cargo test --test byte_streams", "The job was not acquired by Runner of type hosted"],
                      3: ["The job was not acquired by Runner of type hosted even after multiple attempts"]}
        reply = self.command("why")
        self.assertEqual(reply.count("cargo test --test byte_streams"), 1)
        self.assertEqual(reply.count("GitHub had no machine"), 1)
        for text in ("rm -rf", "@everyone", GATE):
            self.assertNotIn(text, reply)

    def test_event_origin(self):
        for path, value in [("sender", {"id": 55}), ("action", "edited"), ("issue", {"number": 3}),
                            ("repository", {"full_name": "other/repo"})]:
            self.bot.handle(dict(self.event, **{path: value}))
        self.assertEqual(self.writes, [])
        self.bot.handle(self.event)
        self.assertEqual(self.writes[0][0], "repos/team/iris/issues/3/comments")
        self.assertIn("aaaaaaaaaaaa", self.writes[0][1]["body"])

    def test_api_failure_does_not_report_success(self):
        def fail(method, endpoint, body=None):
            if endpoint == "graphql" and body["query"] == ENQUEUE:
                raise Failure("Queue rejected")
            return self.request(method, endpoint, body)
        self.bot.request = fail
        self.event["comment"]["body"] = "@pupil r+ aaaaaaaaaaaa"
        with self.assertRaises(Failure):
            self.bot.handle(self.event)
        self.assertIn("Queue rejected", self.writes[0][1]["body"])


class Requests(unittest.TestCase):
    def ask(self, method, *answers):
        """How often GitHub is asked, and what comes of it, if it answers like this."""
        results = [subprocess.CompletedProcess([], int(bool(error)), "[1]", error) for error in answers]
        with mock.patch("pupil.subprocess.run", side_effect=results) as run, mock.patch("pupil.time.sleep"):
            try:
                return run, api(method, "repos/team/iris")
            except Failure as error:
                return run, str(error)

    def test_read_again_when_github_does_not_answer(self):
        run, result = self.ask("GET", "connection reset", "gh: Bad Gateway (HTTP 502)", "")
        self.assertEqual((run.call_count, result), (3, [1]))
        run, result = self.ask("GET", "reset", "reset", "reset")
        self.assertIn("did not answer", result)
        run, result = self.ask("GET", "gh: Not Found (HTTP 404)", "")
        self.assertEqual(run.call_count, 1)
        self.assertIn("HTTP 404", result)

    def test_never_write_twice(self):
        run, result = self.ask("POST", "connection reset", "")
        self.assertEqual(run.call_count, 1)
        self.assertIn("did not answer", result)


class Pipeline(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(__file__).resolve().parents[1] / "workflows"
        cls.workflows = {p.name: yaml.load(p.read_text(encoding="utf8"), Loader=yaml.BaseLoader)
                         for p in root.glob("*.yml")}
        cls.ci = cls.workflows["ci.yml"]
        cls.gate = cls.ci["jobs"]["pupil"]

    def test_complete_merge_gate(self):
        self.assertEqual(self.gate["name"], GATE)
        self.assertEqual(self.gate["if"], "always()")
        self.assertEqual(self.ci["on"]["merge_group"]["types"], ["checks_requested"])
        self.assertIn("pull_request", self.ci["on"])
        self.assertEqual(set(self.gate["needs"]), set(self.ci["jobs"]) - {"pupil", "bench", "fuzz"})
        for name in ("native-checks", "installation-checks", "language-checks"):
            path = self.ci["jobs"][name]["uses"].split("/")[-1]
            events = self.workflows[path]["on"]
            expected = {"workflow_call", "workflow_dispatch"}
            if name == "language-checks":
                expected.add("push")
                self.assertEqual(events["push"]["branches"], ["devops/**"])
            self.assertEqual(set(events), expected)

    def test_soak_duration_matches_runtime(self):
        steps = self.workflows["runtime-soak.yml"]["jobs"]["soak"]["steps"]
        step = next(s for s in steps if s.get("name") == "Validate duration before building")
        for duration in ("1", "15000", "7200000", "0", "-1", "7200001", "1.5", "1e5", ""):
            with self.subTest(duration=duration):
                proc = subprocess.run([sys.executable, "-c", step["run"]],
                                      env=dict(os.environ, SOAK_DURATION=duration), capture_output=True)
                self.assertEqual(proc.returncode == 0, duration in ("1", "15000", "7200000"))

    def test_run_gate_code_for_every_result(self):
        code = self.gate["steps"][0]["run"]
        with tempfile.TemporaryDirectory() as tmp:
            for result in ("success", "failure", "cancelled", "skipped", None):
                jobs = {"one": {"result": "success"}, "two": {"result": result}} if result else {}
                env = dict(os.environ, RESULTS=json.dumps(jobs), GITHUB_STEP_SUMMARY=str(Path(tmp)/"summary"))
                proc = subprocess.run([sys.executable, "-c", code], env=env, capture_output=True)
                self.assertEqual(proc.returncode == 0, result == "success", proc.stderr)

    def test_manual_packaging_cannot_publish(self):
        flow = self.workflows["release.yml"]
        jobs = flow["jobs"]
        self.assertEqual(set(flow["on"]), {"workflow_dispatch", "push"})
        self.assertEqual(flow["on"]["push"]["tags"], ["v*"])
        self.assertEqual(jobs["qualification"]["if"], "github.event_name == 'push'")
        self.assertIn("github.event_name == 'push'", jobs["release"]["if"])
        self.assertIn("refs/tags/v", jobs["release"]["if"])
        self.assertIn("needs.qualification.result == 'success'", jobs["release"]["if"])
        self.assertEqual(jobs["rehearsal"]["permissions"], {"contents": "read"})
        self.assertIn("github.event_name == 'workflow_dispatch'", jobs["rehearsal"]["if"])
        for name in ("build", "installers", "extension", "rehearsal"):
            for step in jobs[name]["steps"]:
                if "secrets." in str(step):
                    self.assertIn("github.event_name == 'push'", str(step))
                self.assertNotIn("action-gh-release", step.get("uses", ""))
        for name, job in jobs.items():
            if name.startswith("publish-"):
                self.assertEqual(job["needs"], ["release"])

    def test_release_tag_verification(self):
        code = next(s["run"] for s in self.workflows["release.yml"]["jobs"]["verify"]["steps"]
                    if s.get("id") == "version")
        with tempfile.TemporaryDirectory() as d:
            manifest = Path(d)/"Cargo.toml"
            output = Path(d)/"output"
            for version in ("1.2.3", "1.2.3-rc4"):
                manifest.write_text(f'[package]\nversion = "{version}"\n')
                for event, ref, allowed in (("push", "refs/tags/v"+version, True),
                                            ("push", "refs/tags/v0.0.1", False),
                                            ("push", "refs/heads/v"+version, False),
                                            ("workflow_dispatch", "refs/heads/devops/pupil", True)):
                    output.write_text("")
                    env = dict(os.environ, GITHUB_OUTPUT=str(output), GITHUB_REF=ref, GITHUB_EVENT_NAME=event)
                    result = subprocess.run([sys.executable, "-c", code], cwd=d, env=env, capture_output=True)
                    self.assertEqual(result.returncode == 0, allowed, result.stderr)
                    if allowed:
                        self.assertIn("tag=v"+version, output.read_text())
                        self.assertIn("prerelease="+str("-" in version).lower(), output.read_text())

    def test_only_allowed_actions(self):
        # The repository's list. GitHub refuses a whole job for one action that is not on it, also
        # for one that an allowed action loads. winget-releaser did that, so it is left out here.
        allowed = r"^(\./|actions/|github/|Swatinem/rust-cache@|dtolnay/rust-toolchain@|softprops/action-gh-release@|taiki-e/install-action@)"
        for name, workflow in self.workflows.items():
            for job in workflow["jobs"].values():
                for used in [job.get("uses"), *(step.get("uses") for step in job.get("steps", []))]:
                    if used:
                        self.assertRegex(used, allowed, name)

    def test_release_and_bot_boundaries(self):
        release = self.workflows["release.yml"]["jobs"]
        self.assertEqual(release["qualification"]["uses"], "./.github/workflows/ci.yml")
        for job in ("build", "extension", "release"):
            self.assertTrue({"verify", "qualification"}.issubset(release[job]["needs"]))
        for name, job in release.items():
            if name.startswith("publish-"):
                # Candidates go to the package managers and stores, but not to the Linux repositories.
                wanted = ("needs.release.outputs.prerelease == 'false'" if name == "publish-linux-repos"
                          else "needs.release.result == 'success'")
                self.assertEqual(job["if"], wanted)
                self.assertEqual(job["environment"], "release")
        # Winget cannot hold up Homebrew and Scoop.
        self.assertNotIn("winget", str(release["publish-package-managers"]["steps"]).lower())
        bot = self.workflows["pupil.yml"]
        self.assertEqual(bot["on"], {"issue_comment": {"types": ["created"]}})
        job = bot["jobs"]["command"]
        self.assertEqual(job["permissions"]["contents"], "read")
        self.assertEqual(job["steps"][0]["with"]["ref"], "${{ github.sha }}")
        for step in job["steps"]:
            if "uses" in step:
                self.assertRegex(step["uses"], r"@[a-f0-9]{40}$")
            self.assertNotIn("github.event.comment.body", step.get("run", ""))


if __name__ == "__main__":
    unittest.main()
