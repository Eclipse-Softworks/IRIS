"""Pupil's trusted comment handler. GitHub owns queue state and merging."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from datetime import datetime, timezone
from urllib.parse import quote, urlencode

GATE = "Pupil gate"
HELP = (
    "Use a single line on this pull request.\n\n"
    "* `@pupil status` shows the current revision and queue state.\n"
    "* `@pupil why` lists failing jobs. `@pupil health` checks the default branch and scheduled runs.\n"
    "* `@pupil try` reruns the whole PR workflow. `@pupil retry` retries failed jobs.\n"
    "* `@pupil r+ <sha>` queues a green revision. Copy at least 12 hex digits from status.\n"
    "* `@pupil r-` withdraws it from the queue."
)
QUERY = """
query($owner:String!, $repo:String!, $number:Int!) {
  repository(owner:$owner,name:$repo) {
    pullRequest(number:$number) {
      id state isDraft headRefOid baseRefName isInMergeQueue reviewDecision mergeable
      headRefName headRepository { databaseId }
    }
  }
}"""
ENQUEUE = """
mutation($id:ID!, $sha:GitObjectID!) {
  enqueuePullRequest(input:{pullRequestId:$id,expectedHeadOid:$sha}) {
    mergeQueueEntry { id }
  }
}"""
DEQUEUE = """
mutation($id:ID!) {
  dequeuePullRequest(input:{id:$id}) { mergeQueueEntry { id } }
}"""


class Failure(Exception):
    """A GitHub operation failed. Never copy remote output into a comment."""


def api(method, endpoint, body=None):
    cmd = ["gh", "api", "--method", method, endpoint]
    if body is not None:
        cmd.extend(["--input", "-"])
    try:
        p = subprocess.run(cmd, input=json.dumps(body) if body is not None else None,
                           capture_output=True, text=True, timeout=40)
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise Failure("GitHub CLI unavailable or timed out. Check status before retrying.") from exc
    if p.returncode:
        status = re.search(r"HTTP (\d{3})", p.stderr)
        code = f" (HTTP {status[1]})" if status else ""
        raise Failure(f"GitHub rejected the request{code}. Check permissions, queue settings and run age.")
    try:
        result = json.loads(p.stdout) if p.stdout.strip() else {}
    except ValueError as exc:
        raise Failure("Unexpected response from GitHub.") from exc
    if isinstance(result, dict) and result.get("errors"):
        raise Failure("GitHub declined the queue operation. Refresh the PR and check the branch rules.")
    return result


class Pupil:
    def __init__(self, repo, number, request=api, queue_access=False):
        self.repo = repo
        self.root = f"repos/{repo}"
        self.number = int(number)
        self.request = request
        self.queue_access = queue_access

    def pr(self):
        owner, repo = self.repo.split("/")
        result = self.request("POST", "graphql", {"query": QUERY, "variables": {
            "owner": owner, "repo": repo, "number": self.number}})
        return result["data"]["repository"]["pullRequest"]

    def ci(self, pr):
        # A head commit may be shared by multiple PRs. Some fork runs have an
        # empty pull_requests list, so match the source repository and branch too.
        head = pr["headRefOid"]
        source = pr["headRepository"]
        if not source:
            return None
        path = f"{self.root}/actions/workflows/ci.yml/runs?event=pull_request&head_sha={head}&per_page=100"
        runs = self.request("GET", path)["workflow_runs"]
        matches = []
        for run in runs:
            if (run["event"] != "pull_request" or run["head_sha"] != head
                    or run["path"] != ".github/workflows/ci.yml"
                    or (run.get("head_repository") or {}).get("id") != source["databaseId"]
                    or run["head_branch"] != pr["headRefName"]):
                continue
            if run["pull_requests"] and not any(
                    item["number"] == self.number and item["base"]["ref"] == pr["baseRefName"]
                    for item in run["pull_requests"]):
                continue
            matches.append(run)
        return max(matches, key=lambda r: r["id"], default=None)

    def passed(self, run):
        if run["status"] != "completed" or run["conclusion"] != "success":
            return False
        jobs = self.request("GET", f"{self.root}/actions/runs/{run['id']}/jobs?filter=latest&per_page=100")
        gates = [job for job in jobs["jobs"] if job["name"] == GATE]
        return len(gates) == 1 and gates[0]["conclusion"] == "success"

    def execute(self, text, author):
        match = re.fullmatch(r"@pupil[ \t]+(help|status|why|health|try|retry|r-|r\+[ \t]+[0-9a-f]{12,40})",
                             text.strip(), flags=re.ASCII)
        if not re.fullmatch(r"[A-Za-z0-9-]+", author):
            return None
        permission = self.request("GET", f"{self.root}/collaborators/{author}/permission")
        if permission["permission"] not in ("admin", "maintain", "write"):
            return None
        if not match or match[1] == "help":
            return HELP
        command = match[1].split()[0]
        if command == "health":
            return health_markdown(health(self.repo, self.request))
        pr = self.pr()
        if pr["state"] != "OPEN" or pr["baseRefName"] not in ("master", "main"):
            return "Only open PRs targeting master or main are supported."
        head = pr["headRefOid"]
        short = head[:12]
        queued = pr["isInMergeQueue"]
        if command == "r-":
            if not queued:
                return "This PR is already outside the merge queue."
            if not self.queue_access:
                return "Use GitHub’s Leave queue button until the Pupil App is configured."
            self.request("POST", "graphql", {"query": DEQUEUE, "variables": {"id": pr["id"]}})
            return "Withdrawn from the merge queue."
        if command == "r+":
            if not head.startswith(match[1].split()[1]):
                return f"Stale approval. Inspect the current revision `{short}` before queueing."
            if queued:
                return f"`{short}` is already queued."
            if pr["isDraft"] or pr["mergeable"] != "MERGEABLE":
                return "Mark the PR ready and resolve conflicts or wait for GitHub to determine mergeability."
            if pr["reviewDecision"] not in (None, "APPROVED"):
                return "Resolve the outstanding review requirements first."
        run = self.ci(pr)
        if not run:
            return f"No matching PR build for `{short}`. Check the Actions tab for pending approvals or push an update."
        run_id = int(run["id"])
        link = f"[CI run](https://github.com/{self.repo}/actions/runs/{run_id})"
        state = run["conclusion"] or run["status"]
        if command == "why":
            problems = failed_jobs(self.repo, run_id, self.request)
            details = "\n".join(problem_line(item) for item in problems[:12])
            return f"Revision `{short}` · {link} {state}\n\n" + (details or "No failing jobs reported yet.")
        if command == "status":
            gate = "passed" if self.passed(run) else "pending or blocked"
            return (f"Revision `{short}` · {link} {state} · gate {gate} · "
                    + ("queued" if queued else "outside queue"))
        if run["status"] != "completed":
            return f"{link} is {state}. Wait for it to finish."
        if command in ("try", "retry"):
            if queued:
                return "Withdraw this PR before requesting a new test run."
            if command == "retry" and state not in ("failure", "timed_out", "cancelled"):
                return "No failed jobs to retry. Use `@pupil try` for a full rerun."
            operation = "rerun" if command == "try" else "rerun-failed-jobs"
            self.request("POST", f"{self.root}/actions/runs/{run_id}/{operation}")
            return f"Requested a {'full rerun' if command == 'try' else 'retry of failed jobs'} for `{short}` · {link}."
        if command != "r+" or not self.passed(run):
            return f"Queue blocked. {link} must finish successfully with a passing **{GATE}**."
        if not self.queue_access:
            return "CI passed. Use the Pupil CLI to queue this revision or configure the Pupil App."
        # Atomic revision check on the server. Never substitute a direct merge.
        self.request("POST", "graphql", {"query": ENQUEUE, "variables": {"id": pr["id"], "sha": head}})
        return f"Queued `{short}`. GitHub will test the combined revision before merging."

    def handle(self, event):
        comment = event["comment"]
        if (event["action"] != "created" or "pull_request" not in event["issue"]
                or event["repository"]["full_name"] != self.repo
                or event["issue"]["number"] != self.number
                or event["sender"]["id"] != comment["user"]["id"]
                or comment["user"]["type"] != "User"
                or not comment["body"].startswith("@pupil")):
            return
        try:
            reply = self.execute(comment["body"], comment["user"]["login"])
        except Failure as exc:
            self.reply(str(exc))
            raise
        if reply:
            self.reply(reply)

    def reply(self, message):
        self.request("POST", f"{self.root}/issues/{self.number}/comments",
                     {"body": "**Pupil** · " + message})


def failed_jobs(repo, run_id, request=api):
    result = []
    for page in range(1, 11):
        path = f"repos/{repo}/actions/runs/{int(run_id)}/jobs?filter=latest&per_page=100&page={page}"
        jobs = request("GET", path)["jobs"]
        for job in jobs:
            outcome = job.get("conclusion")
            if outcome in (None, "success", "skipped", "neutral"):
                continue
            step = next((s["name"] for s in job.get("steps", [])
                         if s.get("conclusion") in ("failure", "timed_out")), outcome)
            result.append(dict(job=job["name"], step=step, outcome=outcome,
                               url=f"https://github.com/{repo}/actions/runs/{int(run_id)}/job/{int(job['id'])}"))
        if len(jobs) < 100:
            break
    return result


def problem_line(job):
    # No logs, actor mentions or user-provided Markdown in bot responses.
    def safe(value):
        return re.sub(r"[^a-zA-Z0-9 ._()/+-]", " ", value)[:100]
    return f"- [{safe(job['job'])}]({job['url']}) — {safe(job['step'])}"


def health(repo, request=api, now=None, branch=None):
    root = f"repos/{repo}"
    manual = branch is not None
    branch = branch if manual else request("GET", root)["default_branch"]
    head = request("GET", f"{root}/commits/{quote(branch, safe='')}")["sha"]
    now = now or datetime.now(timezone.utc)
    lanes = []
    checks = (
            ("Compiler CI", "ci", "push", None),
            ("Nightly", "nightly", "schedule", 48),
            ("Runtime soak", "runtime-soak", "schedule", 216),
            ("Release", "release", "push", None))
    if manual:
        checks = (
            ("Compiler CI", "ci", "workflow_dispatch", None),
            ("Nightly checks", "nightly", "workflow_dispatch", None),
            ("Runtime soak", "runtime-soak", "workflow_dispatch", None),
            ("Unsigned rehearsal", "release", "workflow_dispatch", None))
    for name, workflow, event, max_hours in checks:
        query = {"event": event, "per_page": 1}
        if manual or workflow != "release":
            query["branch"] = branch
        path = f"{root}/actions/workflows/{workflow}.yml/runs?" + urlencode(query)
        runs = request("GET", path)["workflow_runs"]
        lane = dict(name=name, state="missing", jobs=[])
        lanes.append(lane)
        if not runs:
            if not manual and workflow == "release":
                lane["state"] = "no tags run"
            continue
        run = runs[0]
        age = (now - datetime.fromisoformat(run["created_at"].replace("Z", "+00:00"))).total_seconds()/3600
        state = run["conclusion"] or run["status"]
        stale = (max_hours is not None and age > max_hours) or ((manual or workflow == "ci") and run["head_sha"] != head)
        lane.update(state=state, stale=stale, created=run["created_at"], sha=run["head_sha"],
                    url=f"https://github.com/{repo}/actions/runs/{int(run['id'])}")
        if state != "success":
            lane["jobs"] = failed_jobs(repo, run["id"], request)
    ok = all(lane["state"] in ("success", "no tags run") and not lane.get("stale") for lane in lanes)
    return dict(repository=repo, branch=branch, sha=head, healthy=ok, lanes=lanes)


def health_markdown(report):
    lines = [f"### IRIS health · `{report['sha'][:12]}`", "", "| Pipeline | Result | Revision |",
             "| --- | --- | --- |"]
    for lane in report["lanes"]:
        label = f"[{lane['name']}]({lane['url']})" if "url" in lane else lane["name"]
        state = lane["state"] + (" · stale" if lane.get("stale") else "")
        lines.append(f"| {label} | {state} | `{lane.get('sha', '-')[:12]}` |")
    for lane in report["lanes"]:
        if lane["jobs"]:
            lines.extend(["", "**" + lane["name"] + "**"])
            lines.extend(problem_line(job) for job in lane["jobs"][:8])
    return "\n".join(lines)


def retry_branch(report, request=api, dry_run=False):
    """Only retry completed manual workflows on the reviewed branch revision."""
    root = "repos/" + report["repository"]
    branch = report["branch"]
    for lane in report["lanes"]:
        state = lane["state"]
        if lane.get("stale") or lane.get("sha") != report["sha"]:
            action = "no current run"
        elif state not in ("failure", "cancelled", "timed_out"):
            action = state
        elif dry_run:
            action = "would retry failed jobs"
        else:
            head = request("GET", f"{root}/commits/{quote(branch, safe='')}")["sha"]
            if head != report["sha"]:
                raise Failure("Branch moved. Check health again.")
            run = int(lane["url"].rsplit("/", 1)[1])
            request("POST", f"{root}/actions/runs/{run}/rerun-failed-jobs")
            action = "retry requested"
        print(f"{lane['name']}   {action}   {lane.get('url', '')}")


def report_health():
    parser = argparse.ArgumentParser(description="Read IRIS operational health through gh.")
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "Eclipse-Softworks/IRIS"))
    parser.add_argument("--branch", help="check four manual workflows against a branch head")
    parser.add_argument("--retry-failed", action="store_true", help="retry failed jobs in current manual runs")
    parser.add_argument("--dry-run", action="store_true", help="preview retries without submitting them")
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--check", action="store_true", help="exit 1 unless all monitored runs are healthy")
    args = parser.parse_args(sys.argv[2:])
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.repo):
        parser.error("expected OWNER/REPOSITORY")
    if args.branch is not None and (not re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_./-]*", args.branch)
                                    or ".." in args.branch):
        parser.error("expected a branch name")
    if args.retry_failed and (not args.branch or args.json or args.check):
        parser.error("--retry-failed requires --branch and cannot be combined with --check or --json")
    if args.dry_run and not args.retry_failed:
        parser.error("--dry-run requires --retry-failed")
    report = health(args.repo, branch=args.branch)
    if args.retry_failed:
        return retry_branch(report, dry_run=args.dry_run)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf8") as summary:
            print(health_markdown(report), file=summary)
    print(json.dumps(report, indent=2) if args.json else health_markdown(report))
    if args.check and not report["healthy"]:
        sys.exit(1)


def cli():
    parser = argparse.ArgumentParser(description="Run Pupil locally as the signed-in gh user.")
    parser.add_argument("number", type=int, help="pull request number")
    parser.add_argument("command", choices=("status", "why", "try", "retry", "r+", "r-"), default="status", nargs="?")
    parser.add_argument("sha", nargs="?")
    parser.add_argument("--repo", default="Eclipse-Softworks/IRIS")
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", args.repo) or args.number <= 0:
        parser.error("expected OWNER/REPOSITORY and a positive PR number")
    if (args.command == "r+") != bool(args.sha) or (args.sha and not re.fullmatch("[a-f0-9]{12,40}", args.sha)):
        parser.error("only r+ requires the reviewed SHA (12 to 40 hex digits)")
    actor = api("GET", "user")["login"]
    command = "@pupil " + args.command + (" " + args.sha if args.sha else "")
    reply = Pupil(args.repo, args.number, queue_access=True).execute(command, actor)
    if not reply:
        raise Failure("Write permission required.")
    print(reply)


def handle_event():
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text(encoding="utf-8"))
    if os.environ["GITHUB_EVENT_NAME"] != "issue_comment" or os.environ["GITHUB_RUN_ATTEMPT"] != "1":
        sys.exit("Pupil only accepts new PR comments.")
    Pupil(os.environ["GITHUB_REPOSITORY"], event["issue"]["number"],
          queue_access=os.environ.get("PUPIL_APP") == "true").handle(event)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["health"]:
            report_health()
        elif os.environ.get("GITHUB_ACTIONS") == "true":
            handle_event()
        else:
            cli()
    except Failure as error:
        sys.exit(str(error))
