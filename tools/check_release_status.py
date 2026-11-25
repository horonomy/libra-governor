#!/usr/bin/env python3
"""Release-status drift check (HORO-2644).

Public pages kept calling v0.0.5 a "candidate" and v0.0.4 the "latest
published release" after the v0.0.5 tag existed. The version text cannot be
generated from the tag everywhere (README, SECURITY.md, integration guides),
so this is the smallest guard: fail when prose

  * says "latest published [release] is vX.Y.Z" and X.Y.Z is not the newest
    vX.Y.Z tag, or
  * labels a version "vX.Y.Z candidate" although that tag already exists.

Historical release notes under docs/ are not scanned. Run from the repo
root with tags fetched (`git fetch --tags`).
"""
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FILES = ["README.md", "SECURITY.md", *map(str, Path("integrations").rglob("*.md")),
         *map(str, Path("site").glob("*.md")), "site/index.html"]
LATEST = re.compile(r"latest\s+\*?published\*?(?:\s+release)?\s+is\s+\**v(\d+\.\d+\.\d+)", re.I)
CANDIDATE = re.compile(r"v(\d+\.\d+\.\d+)\s+candidate", re.I)


def semver(tag):
    return tuple(int(p) for p in tag.lstrip("v").split("."))


def release_tags():
    out = subprocess.run(["git", "tag", "-l", "v*"], cwd=ROOT, capture_output=True,
                         text=True, check=True).stdout.split()
    return sorted((t for t in out if re.fullmatch(r"v\d+\.\d+\.\d+", t)), key=semver)


def findings(text, tags, name="<text>"):
    newest = tags[-1].lstrip("v") if tags else None
    bad = []
    for m in LATEST.finditer(text):
        if newest and m.group(1) != newest:
            bad.append(f"{name}: says latest published is v{m.group(1)}, newest tag is v{newest}")
    for m in CANDIDATE.finditer(text):
        if f"v{m.group(1)}" in tags:
            bad.append(f"{name}: calls v{m.group(1)} a candidate but the tag exists")
    return bad


def main():
    tags = release_tags()
    if not tags:
        print("FAIL: no vX.Y.Z tags found; run `git fetch --tags`", file=sys.stderr)
        return 2
    bad = []
    for f in FILES:
        p = ROOT / f
        if p.is_file():
            bad += findings(p.read_text(encoding="utf-8"), tags, f)
    if bad:
        print("\n".join(bad), file=sys.stderr)
        return 1
    print(f"OK: release status text agrees with tags (newest v{tags[-1].lstrip('v')}).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
