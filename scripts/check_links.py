#!/usr/bin/env python3
"""Checks that every link in the Markdown files to a file or heading of this repository leads somewhere."""

import re
import subprocess
import sys
from functools import lru_cache
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
FENCE = re.compile(r"^\s*(```|~~~).*?^\s*\1", re.S | re.M)
LINK = re.compile(r"!?\[(?:[^\[\]]|\[[^\[\]]*\])*\]\(\s*<?([^)\s>]+)>?(?:\s+[\"'][^)]*)?\)")


@lru_cache(None)
def anchors(path):
    """The names that GitHub gives the headings of a file."""
    text = FENCE.sub("", path.read_text(encoding="utf-8"))
    found, seen = set(re.findall(r"<a (?:id|name)=\"([^\"]+)\"", text)), {}
    for title in re.findall(r"^ {0,3}#{1,6} +(.+?)[ #]*$", text, re.M):
        title = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", title)
        name = re.sub(r"[^\w\- ]", "", title.strip().lower()).replace(" ", "-")
        count = seen.get(name, 0)
        seen[name] = count + 1
        found.add(f"{name}-{count}" if count else name)
    return found


def main():
    # Only what belongs to the repository counts: readers do not have the other files of this folder.
    listed = subprocess.run(["git", "ls-files", "-coz", "--exclude-standard"], cwd=ROOT,
                            capture_output=True, encoding="utf-8", check=True).stdout.split("\0")
    there = {ROOT / name for name in listed if name and (ROOT / name).exists()}
    files = sorted(path for path in there if path.suffix == ".md")
    there |= {folder for path in there for folder in path.parents}
    dead = links = 0
    for page in files:
        text = page.read_text(encoding="utf-8")
        bare = re.sub(r"`[^`\n]*`", lambda m: " " * len(m[0]), FENCE.sub(lambda m: re.sub(r"[^\n]", " ", m[0]), text))
        for match in LINK.finditer(bare):
            target = match[1]
            if re.match(r"[a-z][a-z0-9+.-]*:", target, re.I) and not target.lower().startswith("file:"):
                continue
            links += 1
            name, _, anchor = unquote(target).partition("#")
            goal = (page.parent / name).resolve() if name else page
            if goal not in there:
                reason = "no such file"
            elif anchor and goal.suffix == ".md" and anchor not in anchors(goal):
                reason = "no such heading"
            else:
                continue
            dead += 1
            line = bare.count("\n", 0, match.start()) + 1
            print(f"{page.relative_to(ROOT).as_posix()}:{line}: {target}: {reason}")
    print(f"{links} links in {len(files)} files, {dead} dead")
    return 1 if dead else 0


if __name__ == "__main__":
    sys.exit(main())
