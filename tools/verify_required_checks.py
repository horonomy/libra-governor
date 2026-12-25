#!/usr/bin/env python3
"""Decide whether every required check for one exact commit succeeded.

HORO-3141 LG04-T01. Offline decision logic only: it reads the check-run list
GitHub returns for a commit (``GET /repos/{owner}/{repo}/commits/{sha}/check-runs``,
either the bare list or the ``{"check_runs": [...]}`` object) from a file or
stdin and says PASS or FAIL per required check. It does no network access and
is not wired into any workflow or release gate; a later, separately reviewed
change may call it from a ``verify-tests`` job.

Rules:
- all seven required checks must be present, finished and ``success``;
- a missing check, a check still running, or any other conclusion fails and is
  named in the output;
- an empty list (a commit with no CI record) fails every check;
- when a check ran more than once (a rerun), the most recent run decides, so an
  old failure followed by a newer success passes and an old success followed by a
  newer failure or a still-running rerun fails;
- checks that are not required are ignored.

Exit status: 0 all required checks succeeded, 1 at least one did not, 2 bad input.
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
    """The check-run document is not a list of check runs."""


def _runs(document: object) -> list[dict]:
    if isinstance(document, dict) and "check_runs" in document:
        document = document["check_runs"]
    if not isinstance(document, list) or not all(isinstance(r, dict) for r in document):
        raise InputError("expected a list of check runs or an object with a check_runs list")
    return document


def _latest_by_name(runs: Iterable[dict]) -> dict[str, dict]:
    best: dict[str, tuple[tuple[str, int], dict]] = {}
    for run in runs:
        name = run.get("name")
        if not isinstance(name, str):
            continue
        stamp = run.get("completed_at") or run.get("started_at") or ""
        key = (str(stamp), int(run.get("id") or 0))
        if name not in best or key > best[name][0]:
            best[name] = (key, run)
    return {name: run for name, (_, run) in best.items()}


def evaluate(document: object, required: Iterable[str] = REQUIRED) -> tuple[bool, list[str]]:
    """Return ``(ok, report)``; one ``PASS``/``FAIL`` line per required check."""
    latest = _latest_by_name(_runs(document))
    report: list[str] = []
    ok = True
    for name in required:
        run = latest.get(name)
        if run is None:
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
    if len(argv) != 2 or argv[0] != "--checks-json":
        print("usage: verify_required_checks.py --checks-json FILE|-  |  --list-required", file=sys.stderr)
        return 2
    try:
        text = sys.stdin.read() if argv[1] == "-" else Path(argv[1]).read_text(encoding="utf-8")
        ok, report = evaluate(json.loads(text))
    except (OSError, json.JSONDecodeError, InputError) as error:
        print(f"verify_required_checks: bad input: {error}", file=sys.stderr)
        return 2
    print("\n".join(report))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
