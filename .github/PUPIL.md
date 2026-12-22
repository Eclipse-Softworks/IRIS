# Pupil

Pupil coordinates IRIS pull requests. GitHub's merge queue owns ordering, tests the combined revision and performs the merge. Pupil has no direct merge or branch protection bypass.

## Solo maintainer

Run from a trusted checkout with Python 3.11+ and GitHub CLI signed in to the intended account. Local commands print results without posting comments. Status is read-only. Use the actual PR number and the revision you reviewed.

```sh
gh auth status
python .github/scripts/pupil.py 42 status
python .github/scripts/pupil.py 42 retry
python .github/scripts/pupil.py 42 r+ 0123456789ab
python .github/scripts/pupil.py 42 r-
```

After the workflow reaches the default branch, a collaborator with write permission can also leave one command per new PR comment. Editing a comment or rerunning a command workflow will not repeat a decision.

| Comment | Result |
| --- | --- |
| `@pupil help` | Command reference |
| `@pupil status` | Current head, link to CI, gate and queue state |
| `@pupil try` | Rerun the current revision's completed CI workflow |
| `@pupil retry` | Retry failed jobs in that workflow |
| `@pupil r+ 0123456789ab` | Enqueue the reviewed revision. Use 12–40 lowercase hex characters |
| `@pupil r-` | Withdraw the PR from the queue |

Try and retry require an existing GitHub PR run within the rerun window. Approve a pending fork workflow through GitHub first. Queueing requires an open, mergeable, non-draft PR to master or main, successful CI and a successful **Pupil gate** job. GitHub's existing review requirements still apply. No extra reviewer is imposed. The enqueue mutation includes the full expected head SHA. If a contributor pushes during approval, inspect the replacement revision before approving it.

## Activation order

1. Review the branch against the current default branch. A push to `devops/**` tests the automation in isolation. A PR to master or main runs full CI. Fix outstanding compiler, packaging or runner failures before making the gate mandatory. Never skip the failing jobs to get a green gate.
2. Once the workflows are on the default branch, verify that **Pupil gate** reports from GitHub Actions on a normal PR. Replace obsolete required job names only after the new check exists. If organizational rules restrict write tokens, allow the command workflow the scoped permissions it declares.
3. In Settings → Rules → Rulesets or the existing branch protection, target the exact default branch. Require PRs, add **Pupil gate** from GitHub Actions as a required check, and enable **Require merge queue**. A solo maintainer can leave the approval count at zero. Preserve other existing protections. Start with one PR per group, one concurrent build and a timeout long enough for the platform jobs, for example 90 minutes. Do not enable a second conflicting rule. See [GitHub merge queue setup](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue).
4. Test a small PR. Request status, queue the reviewed SHA with the local CLI, and confirm CI runs on the merge group. Use `r-` while the entry is pending to test cancellation. Requeue only when ready to merge.
5. Optional dedicated identity for comments and queue commands is described below. The CLI uses your existing GitHub permissions and can manage the queue without an App.

## Bot identity

By default the **Pupil** workflow replies through `github-actions[bot]`. Help, status and reruns use the repository token. Comment-based queue mutations require a separate GitHub App installation so downstream events can trigger required checks. See [workflow trigger rules](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow) and [the installation token action](https://github.com/actions/create-github-app-token).

- Register a private GitHub App under the organization. Use an available name such as **IRIS Pupil**. Disable webhooks. The workflow receives the comment event.
- Grant repository Actions, Contents and Pull requests read/write, with the default Metadata read permission. Install only on IRIS. Give it no administrator access or ruleset bypass.
- Save the App private key as the **Actions secret** `PUPIL_PRIVATE_KEY` and its Client ID as **Actions variable** `PUPIL_CLIENT_ID`. Set the variable last. Keep the key outside the working tree. The workflow mints a short-lived token scoped to the current repository.
- To revert to the built-in identity, remove the variable first, then retire the secret and installation. Disable the Pupil workflow to stop all comment commands. Existing queue entries must be withdrawn separately.

## Pipeline map

- **Pipeline checks** runs tests and actionlint on DevOps branches and as a reusable prerequisite of CI.
- **CI** runs for PRs, merge groups, selected protected branch pushes, manual dispatches and release qualification. It calls Native Smoke, Install Smoke and v1-checks. The final **Pupil gate** summarizes prerequisites and rejects failed, skipped and cancelled jobs. Post-push benchmarks and fuzzing run separately from the merge decision.
- **Release** verifies the version tag, reruns CI on the tagged commit, then permits packaging, signing and publication. Prereleases skip stable package channels. Pupil never creates tags.
- **Nightly** and **Runtime Soak** remain scheduled and manually dispatchable. Check their independent results with `gh run list -R Eclipse-Softworks/IRIS --limit 20`.
- **Dependabot** groups weekly updates for Actions, Cargo and the VS Code extension. It does not approve or merge updates.

## Local checks

```sh
python -m pip install PyYAML==6.0.3
python -m unittest discover -s .github/scripts -p "test_pupil*.py" -v
go run github.com/rhysd/actionlint/cmd/actionlint@v1.7.12 -shellcheck= -pyflakes=
```

The tests simulate GitHub responses and execute the actual gate script with passing, missing, failed, skipped and cancelled results. Live queue behavior requires the branch rules and a real PR. The trusted command workflow checks out only default-branch scripts. Never check out an untrusted PR or execute its code in the command job.
