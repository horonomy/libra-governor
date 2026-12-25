#!/usr/bin/env python3
"""Decide whether every required check for one exact commit succeeded.

HORO-3141 LG04-T01. Offline decision logic only: it reads the check-run list
GitHub returns for a commit and says PASS or FAIL per required check. It does no
network access and is not wired into any workflow or release gate; a later,
separately reviewed change may call it from a ``verify-tests`` job.

Trusted transport (this tool does not authenticate its input; the workflow step
that feeds it is the trust root):
- the JSON must be the response of ``GET /repos/{owner}/{repo}/commits/{sha}/check-runs``
  (all pages, ``per_page=100``), fetched in the same workflow run with the run's own
  read-only token (``checks: read``), never a file from the tag, the repository or an
  input;
- ``--expected-sha`` must come from the event itself (``github.sha`` of the tag-push
  run), never from the JSON or from user input.
Known limit, not checked here: a check run is matched by name only, not by the GitHub
App that produced it, so another app publishing a run with a required name is not
distinguished.

Rules (all fail closed):
- every required check must be present, finished and ``success`` for the expected sha;
- a required-named run whose ``head_sha`` is missing or is not the expected sha is
  rejected before it can count, and fails that check (it is never ignored);
- a missing check, a check still running or queued, or any other conclusion fails and
  is named in the output; an empty list (no CI record) fails every check;
- when a check ran more than once (a rerun), the run with the highest check-run id
  decides: ids exist on every run, queued and in-progress included, and grow with
  creation, whereas timestamps are null until a run starts or finishes. So an old
  failure followed by a newer success passes, and an old success followed by a newer
  failure, a queued rerun or a running rerun fails;
- every run needs a positive integer ``id`` (not a string, bool, float or missing), two
  runs may not share an id, and a document whose ``total_count`` differs from the number
  of runs listed (a truncated page) is rejected: all are input errors, exit 2;
- checks that are not required are ignored.

Exit status: 0 all required checks succeeded for the expected sha, 1 at least one did
not, 2 bad input or a missing/invalid ``--expected-sha``.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path
from typing import Iterable

#: The seven required checks on ``main`` (docs/release-procedure-v0.0.5.md, R2).
REQUIRED: tuple[str, ...] = (
    "cargo fmt",
    "cargo clippy",
    "cargo build & test (ubuntu-latest)",
    "cargo build & test (macos-latest)",
    "Analyze (actions)",
    "Analyze (python)",
    "Analyze (rust)",
)


class InputError(ValueError):
    """The check-run document or the expected sha is not usable; callers exit 2."""


_SHA = re.compile(r"^[0-9a-f]{40}$")


def _expected(sha: object) -> str:
    if not isinstance(sha, str) or not _SHA.match(sha):
        raise InputError("expected sha must be a full 40-character lowercase hex commit id")
    return sha


def _runs(document: object) -> list[dict]:
    is_object = isinstance(document, dict) and "check_runs" in document
    total = document.get("total_count") if is_object else None
    if is_object:
        document = document["check_runs"]
    if not isinstance(document, list) or not all(isinstance(r, dict) for r in document):
        raise InputError("expected a list of check runs or an object with a check_runs list")
    if is_object and (isinstance(total, bool) or not isinstance(total, int) or total != len(document)):
        raise InputError(f"incomplete check-run list: total_count={total!r} but {len(document)} runs given")
    seen: set[int] = set()
    for run in document:
        run_id = run.get("id")
        if isinstance(run_id, bool) or not isinstance(run_id, int) or run_id <= 0:
            raise InputError(f"check run {run.get('name')!r} has a malformed id: {run_id!r}")
        if run_id in seen:
            raise InputError(f"duplicate check-run id {run_id}")
        seen.add(run_id)
    return document


def _latest_by_name(runs: Iterable[dict]) -> dict[str, dict]:
    best: dict[str, dict] = {}
    for run in runs:
        name = run.get("name")
        if isinstance(name, str) and (name not in best or run["id"] > best[name]["id"]):
            best[name] = run
    return best


def evaluate(
    document: object, expected_sha: object, required: Iterable[str] = REQUIRED
) -> tuple[bool, list[str]]:
    """Return ``(ok, report)``; one ``PASS``/``FAIL`` line per required check."""
    sha = _expected(expected_sha)
    required = tuple(required)
    runs = _runs(document)
    foreign: dict[str, list[dict]] = {}
    own: list[dict] = []
    for run in runs:
        name = run.get("name")
        if name in required and run.get("head_sha") != sha:
            foreign.setdefault(name, []).append(run)
        else:
            own.append(run)
    latest = _latest_by_name(own)
    report: list[str] = []
    ok = True
    for name in required:
        run = latest.get(name)
        if name in foreign:
            bad = foreign[name][0]
            report.append(
                f"FAIL {name}: run {bad['id']} is for head_sha={bad.get('head_sha')!r}, not the expected commit"
            )
            ok = False
        elif run is None:
            report.append(f"FAIL {name}: missing (no check run recorded for this commit)")
            ok = False
        elif run.get("status") != "completed":
            report.append(f"FAIL {name}: not finished (status={run.get('status')})")
            ok = False
        elif run.get("conclusion") != "success":
            report.append(f"FAIL {name}: conclusion={run.get('conclusion')}")
            ok = False
        else:
            report.append(f"PASS {name}")
    return ok, report


_JOB = re.compile(r"^  ([A-Za-z0-9_-]+):\s*$")
_NAME = re.compile(r"^    name:\s*(.+?)\s*$")
_MATRIX_REF = re.compile(r"\$\{\{\s*matrix\.([A-Za-z0-9_-]+)\s*\}\}")


def workflow_job_names(workflow_text: str) -> set[str]:
    """Check names a workflow defines, expanding ``matrix.<key>`` inline lists.

    A small line parser (no YAML dependency) for the two shapes these workflows
    use: a literal job ``name:`` or a name with one ``${{ matrix.key }}``
    placeholder whose values are an inline ``key: [a, b]`` list in the same job.
    """
    names: set[str] = set()
    in_jobs = False
    block: list[str] = []

    def flush() -> None:
        if not block:
            return
        name = next((m.group(1) for line in block if (m := _NAME.match(line))), None)
        if name is None:
            return
        name = name.strip("\"'")
        ref = _MATRIX_REF.search(name)
        if not ref:
            names.add(name)
            return
        key = ref.group(1)
        for line in block:
            values = re.match(rf"^\s+{re.escape(key)}:\s*\[(.*)\]\s*$", line)
            if values:
                for value in (v.strip().strip("\"'") for v in values.group(1).split(",")):
                    names.add(_MATRIX_REF.sub(value, name))

    for line in workflow_text.splitlines():
        if line.startswith("jobs:"):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        if _JOB.match(line):
            flush()
            block = [line]
        else:
            block.append(line)
    flush()
    return names


def workflow_names_in(directory: Path) -> set[str]:
    names: set[str] = set()
    for path in sorted(directory.glob("*.yml")):
        names |= workflow_job_names(path.read_text(encoding="utf-8"))
    return names


def main(argv: list[str]) -> int:
    if argv in (["--list-required"], ["--list-required", "--"]):
        print("\n".join(REQUIRED))
        return 0
    usage = "usage: verify_required_checks.py --checks-json FILE|- --expected-sha SHA40  |  --list-required"
    if len(argv) != 4 or argv[0] != "--checks-json" or argv[2] != "--expected-sha":
        print(usage, file=sys.stderr)
        return 2
    try:
        text = sys.stdin.read() if argv[1] == "-" else Path(argv[1]).read_text(encoding="utf-8")
        ok, report = evaluate(json.loads(text), argv[3])
    except (OSError, json.JSONDecodeError, InputError) as error:
        print(f"verify_required_checks: bad input: {error}", file=sys.stderr)
        return 2
    print("\n".join(report))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
