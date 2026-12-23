"""Split long platform suites at Cargo test-binary boundaries."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

# Approximate multiples of a normal integration test, from the platform logs.
# Future test binaries participate automatically, even before they have timing data.
WEIGHTS = {"iris_corpus": 44, "examples_showcase": 15, "app_bundle": 11,
           "stdlib": 7, "coverage_matrix": 5}


def partition(names, count):
    if count < 1 or len(names) < count or len(set(names)) != len(names):
        raise ValueError("expected unique test names and nonempty shards")
    groups = [[] for _ in range(count)]
    weights = [0] * count
    for name in sorted(names, key=lambda n: (-WEIGHTS.get(n, 1), n)):
        slot = weights.index(min(weights))
        groups[slot].append(name)
        weights[slot] += WEIGHTS.get(name, 1)
    return groups


def commands(target, shard, count, metadata):
    if not 1 <= shard <= count:
        raise ValueError("invalid test shard")
    base = ["cargo", "test", "--color", "never", "--locked", "--no-fail-fast", "--target", target]
    if count == 1:
        return [base]
    root = Path("Cargo.toml").resolve()
    package, = [p for p in metadata["packages"] if Path(p["manifest_path"]).resolve() == root]
    if metadata["workspace_default_members"] != [package["id"]]:
        raise ValueError("update the shard plan for the new workspace members")
    targets = package["targets"]
    names = [t["name"] for t in targets if t["kind"] == ["test"] and t["test"]]
    selected = partition(names, count)[shard - 1]
    suites = []
    tests = base.copy()
    if shard == 1:
        tests.extend(["--lib", "--bins"])
        # Explicit target selection disables Cargo's implicit examples and doctests.
        if any(t["kind"] == ["example"] for t in targets):
            suites.append(["cargo", "build", "--locked", "--examples", "--target", target])
        for t in targets:
            if t["test"] and t["kind"] in (["example"], ["bench"]):
                tests.extend(["--" + t["kind"][0], t["name"]])
        suites.append(base + ["--doc"])
    for name in selected:
        tests.extend(["--test", name])
    return [tests, *suites]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target")
    parser.add_argument("shard", type=int)
    parser.add_argument("count", type=int)
    args = parser.parse_args()
    meta = None
    if args.count > 1:
        meta = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version=1"]))
    failed = False
    for cmd in commands(args.target, args.shard, args.count, meta):
        print("Running", *cmd, flush=True)
        if subprocess.run(cmd).returncode:
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
