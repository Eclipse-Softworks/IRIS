"""What Pupil does by itself: labels, a welcome, results of CI, and jobs that got no machine.

Runs from the default branch only. It reads GitHub's data about a pull request, never its files.
A pull request is sorted when one of its CI runs ends: GitHub does not let `pull_request_target`
run in a public repository unless a policy allows it, and a finished run needs no such trust.
"""
import json
import os
from pathlib import Path
import re
import sys
from urllib.parse import urlencode

from pupil import GATE, MOST_ATTEMPTS, Failure, api, explain, failed_jobs

MARK = "<!-- pupil:result -->"
GREETING = "<!-- pupil:welcome -->"
BOTS = ("github-actions[bot]",)
MOST_LABELS = 4
# The first line that fits a path counts.
AREAS = (
    ("area: ros2", r"tools/ros2/|src/runtime/ros2/|src/stdlib/ros2|build_ros2_bridge\.py|docs/ros2"),
    ("area: evolution", r"src/(evolution|sandbox|agent)/|src/security\.rs|crates/iris_(evolve_host|govern|ffi)/"),
    ("area: editor", r"vscode-iris/|linguist/|src/(lsp|dap|debugger)"),
    ("area: packages", r"installer/|packaging/|registry/|docker/|src/(pkg|package_manager|setup|upgrade)\b"),
    ("area: interpreter", r"src/interp/|src/(repl|profiler)\.rs"),
    ("area: runtime", r"src/runtime/"),
    ("area: library", r"src/stdlib/|crates/"),
    ("area: ci", r"\.github/|scripts/"),
    ("documentation", r"docs/|examples/|.*\.md$"),
    ("area: compiler", r"src/|build\.rs|Cargo\.(toml|lock)"),
)
# Answers of the issue forms. Each has to be a line of its own.
ANSWERS = {
    "Windows x64": "system: windows", "Windows ARM64": "system: windows",
    "Linux x64": "system: linux", "Linux ARM64": "system: linux",
    "macOS Apple silicon": "system: macos", "macOS Intel": "system: macos",
    "Only in the interpreter": "area: interpreter",
    "- [X] It worked in an earlier version of IRIS.": "regression",
    "- [x] It worked in an earlier version of IRIS.": "regression",
}
WELCOME = GREETING + """
**Pupil** · Thank you for your first contribution to IRIS!

* **Checks:** they run on Linux, Windows and macOS and take one to two hours. For a first contribution GitHub waits until a maintainer starts them.
* **Review:** a maintainer reads the change. The project is small, so this can take some days.
* **Questions:** just ask here. `@pupil status` and `@pupil why` tell how the checks went.

[The contributing guide](https://github.com/{repo}/blob/{branch}/docs/CONTRIBUTING.md) has the details."""


class Watch:
    def __init__(self, repo, request=api):
        self.repo = repo
        self.root = f"repos/{repo}"
        self.request = request

    def label(self, number, names):
        if names:
            self.request("POST", f"{self.root}/issues/{int(number)}/labels", {"labels": names})

    def comment(self, number, body):
        self.request("POST", f"{self.root}/issues/{int(number)}/comments", {"body": body})

    # ---- a pull request, when a CI run of it ends, and a new issue

    def sort(self, pr):
        """Labels, if it has none of the areas yet, and a welcome for a first contribution, once."""
        number = int(pr["number"])
        if not {label["name"] for label in pr.get("labels") or []} & {label for label, _ in AREAS}:
            files = self.request("GET", f"{self.root}/pulls/{number}/files?per_page=100")
            self.label(number, areas(file["filename"] for file in files))
        first = pr["author_association"] in ("FIRST_TIMER", "FIRST_TIME_CONTRIBUTOR")
        if first and pr["user"]["type"] == "User" and not self.own_comment(number, GREETING):
            self.comment(number, WELCOME.format(repo=self.repo, branch=pr["base"]["repo"]["default_branch"]))

    def issue(self, event):
        lines = [line.strip() for line in (event["issue"].get("body") or "").splitlines()]
        self.label(event["issue"]["number"], sorted({ANSWERS[line] for line in lines if line in ANSWERS}))

    # ---- a finished workflow

    def finished(self, event):
        run_id = int(event["workflow_run"]["id"])
        # The event may be old by now.
        run = self.request("GET", f"{self.root}/actions/runs/{run_id}")
        if run["status"] != "completed" or run["run_attempt"] != event["workflow_run"]["run_attempt"]:
            return
        ci_of_a_pull_request = run["event"] == "pull_request" and run["path"] == ".github/workflows/ci.yml"
        pr = self.pull_request_of(run) if ci_of_a_pull_request else None
        if pr:
            self.sort(pr)
        problems = []
        # A run whose only trouble is a missing machine can also count as cancelled.
        if run["conclusion"] not in ("success", "skipped", "action_required"):
            problems = [job for job in failed_jobs(self.repo, run_id, self.request) if job["job"] != GATE]
            # Only when nothing else is wrong: a real failure needs a change, and that a new run.
            if problems and all(job["lost"] for job in problems) and run["run_attempt"] < MOST_ATTEMPTS:
                self.request("POST", f"{self.root}/actions/runs/{run_id}/rerun-failed-jobs")
                print(f"No machine for {len(problems)} jobs of run {run_id}: asked again.")
                return
        if pr:
            self.report(run, pr, problems)

    def report(self, run, pr, problems):
        if run["conclusion"] in ("cancelled", "skipped", "action_required"):
            return
        number = int(pr["number"])
        old = self.own_comment(number, MARK)
        link = f"[the checks](https://github.com/{self.repo}/actions/runs/{int(run['id'])})"
        short = run["head_sha"][:12]
        if run["conclusion"] == "success":
            if old:  # without an earlier failure, GitHub's green mark says enough
                self.edit(old, f"All {link} of `{short}` passed.")
            return
        body = (f"Some of {link} of `{short}` failed.\n\n" + explain(problems)
                + "\n\nPush a correction, or ask here if something is unclear. If it has nothing to do "
                  "with your change, `@pupil retry` runs the failed jobs again.")
        if old:
            self.edit(old, body)
        else:
            self.comment(number, f"{MARK}\n**Pupil** · {body}")

    def edit(self, comment, body):
        self.request("PATCH", f"{self.root}/issues/comments/{int(comment)}", {"body": f"{MARK}\n**Pupil** · {body}"})

    def pull_request_of(self, run):
        """The open pull request whose newest revision this run tested. GitHub names none for a fork."""
        source = run.get("head_repository") or {}
        if not source or not run["head_branch"]:
            return None
        query = urlencode({"state": "open", "per_page": 100,
                           "head": f"{source['owner']['login']}:{run['head_branch']}"})
        found = [pr for pr in self.request("GET", f"{self.root}/pulls?{query}")
                 if pr["head"]["sha"] == run["head_sha"] and (pr["head"]["repo"] or {}).get("id") == source["id"]
                 and pr["base"]["ref"] in ("master", "main")]
        return found[0] if len(found) == 1 else None

    def own_comment(self, number, mark):
        for page in range(1, 6):
            comments = self.request("GET", f"{self.root}/issues/{number}/comments?per_page=100&page={page}")
            for comment in comments:
                if comment["user"]["login"] in BOTS and comment["body"].startswith(mark):
                    return comment["id"]
            if len(comments) < 100:
                return None
        return None


def areas(files):
    """The labels for the changed files, the one with most files first."""
    count = {}
    for name in files:
        label = next((label for label, pattern in AREAS if re.match(pattern, name)), None)
        if label:
            count[label] = count.get(label, 0) + 1
    return sorted(count, key=lambda label: (-count[label], label))[:MOST_LABELS]


def main():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    watch = Watch(os.environ["GITHUB_REPOSITORY"])
    actions = {"issues": watch.issue, "workflow_run": watch.finished}
    if event["repository"]["full_name"] != watch.repo:
        sys.exit("This event is of another repository.")
    actions[os.environ["GITHUB_EVENT_NAME"]](event)


if __name__ == "__main__":
    try:
        main()
    except Failure as error:
        sys.exit(str(error))
