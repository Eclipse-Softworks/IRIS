# Pupil

Pupil coordinates IRIS pull requests. GitHub's merge queue owns ordering, tests the combined revision and performs the merge. Pupil has no direct merge or branch protection bypass.

## Solo maintainer

Run from a trusted checkout with Python 3.11+ and GitHub CLI signed in to the intended account. Local commands print results without posting comments. Status is read-only. Use the actual PR number and the revision you reviewed.

```sh
gh auth status
python .github/scripts/pupil.py health
python .github/scripts/pupil.py 42 why
python .github/scripts/pupil.py 42 status
python .github/scripts/pupil.py 42 retry
python .github/scripts/pupil.py 42 r+ 0123456789ab
python .github/scripts/pupil.py 42 r-
```

After the workflow reaches the default branch, a collaborator with write permission can also leave one command per new PR comment. Editing a comment or rerunning a command workflow will not repeat a decision.

| Comment | Who | Result |
| --- | --- | --- |
| `@pupil help` | author, maintainers | Command reference |
| `@pupil status` | author, maintainers | Current head, link to CI, gate, review and queue state |
| `@pupil why` | author, maintainers | First failing step and job link for each failure on the current PR revision, and the `cargo test` commands that show it locally |
| `@pupil retry` | author, maintainers | Retry failed jobs in that workflow. An author can do that until the workflow ran five times |
| `@pupil test 0123456789ab` | maintainers | Start the checks of a first contribution, for the revision you looked at |
| `@pupil health` | maintainers | Default branch, scheduled checks and latest release run |
| `@pupil try` | maintainers | Rerun the current revision's completed CI workflow |
| `@pupil r+ 0123456789ab` | maintainers | Enqueue the reviewed revision. Use 12–40 lowercase hex characters |
| `@pupil r-` | maintainers | Withdraw the PR from the queue |

Maintainers are people with write access. Others than these and the author of the pull request get no answer.

## What Pupil does by itself

The workflow **Pupil watch** runs the script of the default branch. It reads what GitHub knows about a pull request and never its files, so a contribution cannot run anything with its permissions.

- **A pull request** gets labels for the parts it changes when a CI run of it ends, if it has none of these labels yet. The first one of a contributor also gets a welcome that explains the checks and the review. Pupil waits for CI because GitHub does not run `pull_request_target` in a public repository without a policy that allows it.
- **A new issue** gets labels for the system and backend chosen in the form.
- **Failed checks** are told in one comment on the pull request, which is kept up to date. A pull request that is green from the start gets none.
- **Jobs that got no machine from GitHub,** as happens with macOS, are started again when nothing else has failed, until the workflow ran five times. This also covers Nightly, Runtime Soak and the smoke tests, but not releases.

Try and retry require an existing GitHub PR run within the rerun window. Start a pending fork workflow with `@pupil test` or on GitHub first. Queueing requires an open, mergeable, non-draft PR to master or main, successful CI and a successful **Pupil gate** job. GitHub's review requirements still apply. The enqueue mutation includes the full expected head SHA. If a contributor pushes during approval, inspect the replacement revision before approving it.

## Activation order

1. Review the branch against the current default branch. A push to `devops/**` runs Pipeline checks. Language checks also run unless the push only edits the automation files listed in the workflow. A PR to master or main runs full CI. Fix outstanding compiler, packaging or runner failures before making the gate mandatory. Never skip the failing jobs to get a green gate.
2. Once the workflows are on the default branch, verify that **Pupil gate** reports from GitHub Actions on a normal PR. Replace obsolete required job names only after the new check exists. If organizational rules restrict write tokens, allow the command workflow the scoped permissions it declares.
3. [The rules](rulesets/README.md) require a pull request, the approval of a code owner and a green **Pupil gate** for master. Administrators can pass them, but only in a pull request. What is left is **Require merge queue**, which the queue commands need: switch it on in Settings → Rules once the workflows are on the default branch. Start with one PR per group, one concurrent build and a timeout long enough for the platform jobs, for example 120 minutes. See [GitHub merge queue setup](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue).
4. Test a small PR. Request status, queue the reviewed SHA with the local CLI, and confirm CI runs on the merge group. Use `r-` while the entry is pending to test cancellation. Requeue only when ready to merge.
5. Optional dedicated identity for comments and queue commands is described below. The CLI uses your existing GitHub permissions and can manage the queue without an App.

## Bot identity

By default the **Pupil** workflow replies through `github-actions[bot]`. Help, status and reruns use the repository token. Comment-based queue mutations require a separate GitHub App installation so downstream events can trigger required checks. See [workflow trigger rules](https://docs.github.com/en/actions/how-tos/write-workflows/choose-when-workflows-run/trigger-a-workflow) and [the installation token action](https://github.com/actions/create-github-app-token).

- Register a private GitHub App under the organization. Use an available name such as **IRIS Pupil**. Disable webhooks. The workflow receives the comment event.
- Grant repository Actions, Contents and Pull requests read/write, and Checks read, with the default Metadata read permission. Install only on IRIS. Give it no administrator access or ruleset bypass.
- Save the App private key as the **Actions secret** `PUPIL_PRIVATE_KEY` and its Client ID as **Actions variable** `PUPIL_CLIENT_ID`. Set the variable last. Keep the key outside the working tree. The workflow mints a short-lived token scoped to the current repository.
- To revert to the built-in identity, remove the variable first, then retire the secret and installation. Disable the Pupil workflow to stop all comment commands. Existing queue entries must be withdrawn separately.

## Pipeline map

- **Pipeline checks** runs tests and actionlint on DevOps branches and as a reusable prerequisite of CI.
- **CI** runs for PRs, merge groups, selected protected branch pushes, manual dispatches and release qualification. It calls Native Smoke, Install Smoke and Language checks. The final **Pupil gate** summarizes prerequisites and rejects failed, skipped and cancelled jobs. Post-push benchmarks and fuzzing run separately from the merge decision.
- **Release** verifies the version tag, reruns CI on the tagged commit, then permits packaging, signing and publication. Prereleases skip stable package channels. Pupil never creates tags.
- **Nightly** and **Runtime Soak** remain scheduled and manually dispatchable. Check their independent results with `gh run list -R Eclipse-Softworks/IRIS --limit 20`.
- **Dependabot** groups weekly updates for Actions, Cargo and the VS Code extension. It does not approve or merge updates.

## Operating IRIS

Use `python .github/scripts/pupil.py health --json --check` for machine-readable monitoring. Exit code 1 signals an unhealthy report. The daily **Pupil health** workflow runs at 10:30 UTC, writes a summary and keeps its JSON artifact for 30 days. It checks that CI covers the current default branch head, that nightly and soak started within 48 hours and nine days respectively, and that the latest tag workflow passed. A repository with no release runs is allowed. Missing, stale, running and failed required checks need attention. Follow the job links for logs. A failed release remains visible until a successful rerun or a later release.

If the weekly soak fails, fix the underlying problem on the default branch and run `gh workflow run runtime-soak.yml --ref master -f duration_ms=7200000`. Pupil accepts the latest manual attempt on that branch only when it started after the failed schedule and all four hosts report a successful two-hour soak for that revision. The report links both runs. A manual run cannot replace a missing or overdue schedule. Run `gh workflow run health.yml --ref master` to check again after the soak and compiler CI finish.

**Language checks** builds the workspace, exercises compiler diagnostics, package resolution, editor transports, standard library contracts, CUDA lowering, autodiff, transaction recovery, heap ownership and task capture. It runs the fixed-array and async regressions under AddressSanitizer, exercises a 15-second runtime soak and two native tensor examples, and compares five interpreted programs with separately built executables. It keeps logs and a benchmark measurement for 14 days. CUDA lowering checks run on the host. A hardware run is separate. The weekly Runtime Soak runs for two hours on four hosts. Manual runs accept 1 to 7200000 milliseconds.

**Performance** tracks previous binary size and emits a warning above 20% growth. Default branch and nightly measurements have separate caches. The first successful run establishes a baseline. Subsequent runs fail on invalid or missing timings or a slowdown greater than 50%. Inspect the JSON results, reproduce on the same runner type and retry transient noise. Failed comparisons do not replace the baseline. Cache eviction starts a new series.

**Release** expects full and lightweight archives for each of six targets, eleven installers and one VSIX. The inventory validates the archive layout, LLVM marker and extension identity, then creates `release-manifest.json` and `SHA256SUMS.txt`. Verify a complete download with `sha256sum --check SHA256SUMS.txt`. Review the artifact attestations separately. For a packaging failure, inspect the named job and artifact before rerunning. If published contents are wrong, cut a corrected version and keep existing tags immutable. No release or signing credentials are needed to run the offline inventory tests.

## Retrying a branch

For a transient failure, reuse the current manual runs. Preview the plan, then request retries.

```sh
python .github/scripts/pupil.py health --branch devops/pupil --retry-failed --dry-run
python .github/scripts/pupil.py health --branch devops/pupil --retry-failed
```

Pupil requests GitHub's failed-job retry for completed failures, cancellations and timeouts on the current revision. Successful jobs stay complete. GitHub also repeats dependent jobs such as the gate. Pending, running, missing and stale runs are left alone. To retry one workflow directly, use `gh run rerun RUN_ID --failed`. For a PR use `@pupil retry`.

Intel Mac tests run in three groups and Windows x64 tests in two. Each group is a separate matrix job with its own log artifact. Cargo metadata supplies the test list, including newly added suites. The first group also covers the library, binaries, examples and doctests. All groups must pass. Jobs on the same platform share a dependency cache that can be saved after a test failure. A new commit needs fresh test results. Run only the relevant workflow during development and use the full sequence for qualification.

## Qualifying a branch

Run these commands from the repository with GitHub CLI. Use one revision for all four runs. A push during testing leaves older runs marked stale. Read the results with the last command as often as needed.

```sh
gh workflow run ci.yml --ref devops/pupil
gh workflow run runtime-soak.yml --ref devops/pupil -f duration_ms=60000
gh workflow run nightly.yml --ref devops/pupil -f checks_only=true
gh workflow run release.yml --ref devops/pupil
python .github/scripts/pupil.py health --branch devops/pupil --check
```

- **CI** runs the same merge prerequisites as a PR, including platform tests, native and installation checks, the VS Code extension and the final Pupil gate.
- **Runtime Soak** records elapsed time and iterations in the job summary and retains JSON and process logs for 30 days. It rejects early exits, missing completion markers and stalled progress. The one-minute check above is a smoke test. Omit the duration for the two-hour soak.
- **Nightly** with `checks_only=true` runs native examples, ML checks, performance measurements, size tracking and the Windows installer. The scheduled run also includes the extended campaign.
- **Release** on manual dispatch builds unsigned packages using the version from `Cargo.toml`. It does not run CI a second time, sign, notarize, create a tag or publish. Download the packages within three days and the `unsigned-inventory` report within seven days. An inventory is only generated after all platforms succeed.
- **Pupil health** with `--branch` checks the four latest manual runs on that branch, including in-progress failures. Exit code 1 means a check is missing, stale or unsuccessful. Omit `--branch` to see default-branch health and the latest tag release.

Only a pushed version tag matching the compiler version can reach publication. It runs CI again against the tagged commit. A manual rehearsal never counts as approval to publish.

## Intel macOS packaging

CI and release builds use the same conda-forge Intel binaries. When updating `LLVM_VERSION`, regenerate `packaging/llvm-osx-64.lock` on an Intel Mac, review each package URL and SHA-256 digest, then run the unsigned rehearsal. The packaging job checks the relocated compiler against the macOS SDK.

```sh
version=$(cat LLVM_VERSION)
micromamba create -y -n iris-intel --override-channels -c conda-forge "clang-${version%%.*}=$version" "llvm-tools=$version" "lld=$version" "llvm-openmp=$version"
micromamba list -n iris-intel --explicit --sha256 > packaging/llvm-osx-64.lock
```

## Local checks

```sh
python -m pip install PyYAML==6.0.3
python -m unittest discover -s .github/scripts -p "test_*.py" -v
go run github.com/rhysd/actionlint/cmd/actionlint@v1.7.12 -shellcheck= -pyflakes=
```

The tests simulate GitHub responses and execute the actual gate script with passing, missing, failed, skipped and cancelled results. Live queue behavior requires the branch rules and a real PR. The trusted command workflow checks out only default-branch scripts. Never check out an untrusted PR or execute its code in the command job.
