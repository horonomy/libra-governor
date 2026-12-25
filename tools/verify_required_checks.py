#!/usr/bin/env python3
"""Decide whether every required check for one exact commit succeeded, from the right source.

HORO-3141 LG04-T01. Offline decision logic only: it reads the check-run list GitHub
returns for a commit plus the workflow runs for the same commit and says PASS or FAIL per
required check. It does no network access and is not wired into any workflow or release
gate; a later, separately reviewed change may call it from a ``verify-tests`` job. This
file is the proof logic; the workflow wiring is a different change.

Trusted transport (this tool does not authenticate its input; the workflow step that feeds
it is the trust root):
- ``--checks-json``: the response of ``GET /repos/{owner}/{repo}/commits/{sha}/check-runs``
  (all pages, ``per_page=100``);
- ``--workflow-runs-json``: the response of
  ``GET /repos/{owner}/{repo}/actions/runs?head_sha={sha}`` (all pages, ``per_page=100``);
- both fetched in the same workflow run with its own read-only token, never a file from the
  tag, the repository or an input; ``--expected-sha`` comes from the event (``github.sha``
  of the tag-push run), never from the JSON or user input; ``--workflows-dir`` is the
  ``.github/workflows`` directory of the checkout of that same sha.

Source identity (a check named like a required one must also come from the right place):
- The producing workflow is pinned by the repository contract: each required check name is
  defined by exactly the workflow files under ``--workflows-dir`` (``required_sources``), and a
  check run is accepted only if its check suite belongs to a workflow run of that file path at
  the expected sha. Join: ``check_run.check_suite.id == workflow_run.check_suite_id``.
- The producing GitHub App is NOT pinned anywhere in the repository. It is therefore a required
  input (``--expected-app-id`` and ``--expected-app-slug``), never a built-in default. The
  intended wiring takes both from the verifying job's own check run (the job already runs under
  the app that owns the required checks), so no identity is invented here. Until a caller
  supplies them the result is NOT_VERIFIED (exit 2), and a required check run that lacks
  ``app.id``, ``app.slug``, ``check_suite.id`` or a matching workflow-run record is reported
  ``NOT_VERIFIED provenance`` and fails.

Rules (all fail closed):
- every required check must be present, finished and ``success`` for the expected sha from the
  expected app and workflow;
- a required-named run with a missing or different ``head_sha``, a wrong or missing producing
  app, a missing check suite, or a suite that does not belong to the expected workflow at the
  expected sha is rejected before it can count and fails that check; it is never ignored, even
  if a correct run for the same name also exists;
- a missing check, a check still running or queued, or any other conclusion fails and is named;
  an empty list (no CI record) fails every check;
- when a check ran more than once (a rerun), the run with the highest check-run id decides (ids
  exist on every run, queued included; timestamps are null until a run starts or finishes);
- every run needs a positive integer ``id`` (not a string, bool, float or missing), ids are
  unique, and a document whose ``total_count`` differs from the number of runs listed (a
  truncated page) is rejected: input errors, exit 2;
- checks that are not required are ignored.

Exit status: 0 all required checks succeeded with verified provenance, 1 at least one did not
(including NOT_VERIFIED provenance on a required run), 2 bad input or a missing or invalid
expectation (sha, app id, app slug, workflows directory).
"""

from __future__ import annotations

import json
import re
import sys
from dataclasses import dataclass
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
    """The check-run document, the workflow-run document or an expectation is not usable; callers exit 2."""


_SHA = re.compile(r"^[0-9a-f]{40}$")


def _expected(sha: object) -> str:
    if not isinstance(sha, str) or not _SHA.match(sha):
        raise InputError("expected sha must be a full 40-character lowercase hex commit id")
    return sha


def _positive_int(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value > 0


def _list_of_dicts(document: object, key: str, what: str) -> list[dict]:
    is_object = isinstance(document, dict) and key in document
    total = document.get("total_count") if is_object else None
    if is_object:
        document = document[key]
    if not isinstance(document, list) or not all(isinstance(r, dict) for r in document):
        raise InputError(f"expected a list of {what} or an object with a {key} list")
    if is_object and (isinstance(total, bool) or not isinstance(total, int) or total != len(document)):
        raise InputError(f"incomplete {what} list: total_count={total!r} but {len(document)} given")
    seen: set[int] = set()
    for item in document:
        item_id = item.get("id")
        if not _positive_int(item_id):
            raise InputError(f"{what} entry {item.get('name')!r} has a malformed id: {item_id!r}")
        if item_id in seen:
            raise InputError(f"duplicate {what} id {item_id}")
        seen.add(item_id)
    return document


def _runs(document: object) -> list[dict]:
    return _list_of_dicts(document, "check_runs", "check runs")


@dataclass(frozen=True)
class Provenance:
    """What a required check run must have come from. Built only through :meth:`build`."""

    app_id: int
    app_slug: str
    workflow_runs: tuple[dict, ...]
    sources: dict[str, frozenset[str]]

    @staticmethod
    def build(
        app_id: object, app_slug: object, workflow_runs_document: object, sources: dict[str, frozenset[str]]
    ) -> "Provenance":
        if not _positive_int(app_id):
            raise InputError(f"expected app id must be a positive integer, got {app_id!r}")
        if not isinstance(app_slug, str) or not app_slug.strip():
            raise InputError("expected app slug must be a non-empty string")
        runs = _list_of_dicts(workflow_runs_document, "workflow_runs", "workflow runs")
        for run in runs:
            if not isinstance(run.get("path"), str) or not isinstance(run.get("head_sha"), str):
                raise InputError(f"workflow run {run['id']} lacks a string path or head_sha")
            if not _positive_int(run.get("check_suite_id")):
                raise InputError(f"workflow run {run['id']} has a malformed check_suite_id: {run.get('check_suite_id')!r}")
        return Provenance(app_id, app_slug.strip(), tuple(runs), dict(sources))


def _source_problem(run: dict, sha: str, name: str, prov: Provenance) -> tuple[str, str] | None:
    """Return ``(kind, reason)`` when the run's source cannot be accepted, else None.

    kind is ``rejected`` (a different source was positively identified) or ``NOT_VERIFIED`` (the
    run lacks the fields needed to identify its source, or the expectation is not pinned).
    """
    app = run.get("app")
    if not isinstance(app, dict) or not _positive_int(app.get("id")) or not isinstance(app.get("slug"), str):
        return "NOT_VERIFIED", "has no usable app.id/app.slug"
    if app["id"] != prov.app_id or app["slug"] != prov.app_slug:
        return "rejected", f"was produced by app {app['id']}/{app['slug']}, expected {prov.app_id}/{prov.app_slug}"
    suite = run.get("check_suite")
    if not isinstance(suite, dict) or not _positive_int(suite.get("id")):
        return "NOT_VERIFIED", "has no usable check_suite.id"
    allowed = prov.sources.get(name)
    if not allowed:
        return "NOT_VERIFIED", "has no expected workflow pinned (no workflow file defines this check)"
    owners = [w for w in prov.workflow_runs if w["check_suite_id"] == suite["id"] and w["head_sha"] == sha]
    if not owners:
        return "NOT_VERIFIED", f"has no workflow run recorded for check suite {suite['id']} at this commit"
    if not any(w["path"] in allowed for w in owners):
        paths = sorted({w["path"] for w in owners})
        return "rejected", f"belongs to workflow {paths}, expected {sorted(allowed)}"
    return None


def _latest_by_name(runs: Iterable[dict]) -> dict[str, dict]:
    best: dict[str, dict] = {}
    for run in runs:
        name = run.get("name")
        if isinstance(name, str) and (name not in best or run["id"] > best[name]["id"]):
            best[name] = run
    return best


def evaluate(
    document: object, expected_sha: object, provenance: Provenance, required: Iterable[str] = REQUIRED
) -> tuple[bool, list[str]]:
    """Return ``(ok, report)``; one ``PASS``/``FAIL`` line per required check."""
    sha = _expected(expected_sha)
    if not isinstance(provenance, Provenance):
        raise InputError("a Provenance expectation is required (build it with Provenance.build)")
    required = tuple(required)
    problems: dict[str, str] = {}
    clean: list[dict] = []
    for run in sorted(_runs(document), key=lambda r: r["id"]):
        name = run.get("name")
        if name not in required:
            continue
        if run.get("head_sha") != sha:
            problems.setdefault(name, f"run {run['id']} is for head_sha={run.get('head_sha')!r}, not the expected commit")
            continue
        problem = _source_problem(run, sha, name, provenance)
        if problem is None:
            clean.append(run)
        elif problem[0] == "rejected":
            problems.setdefault(name, f"source rejected: run {run['id']} {problem[1]}")
        else:
            problems.setdefault(name, f"NOT_VERIFIED provenance: run {run['id']} {problem[1]}")
    latest = _latest_by_name(clean)
    report: list[str] = []
    ok = True
    for name in required:
        run = latest.get(name)
        if name in problems:
            report.append(f"FAIL {name}: {problems[name]}")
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

    A small line parser (no YAML dependency) for the two shapes these workflows use: a literal
    job ``name:`` or a name with one ``${{ matrix.key }}`` placeholder whose values are an inline
    ``key: [a, b]`` list in the same job.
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


def required_sources(directory: Path, required: Iterable[str] = REQUIRED) -> dict[str, frozenset[str]]:
    """Map each required check name to the workflow file path(s) that define it (``.github/workflows/<file>``).

    A name no workflow defines is absent from the result, which makes its provenance NOT_VERIFIED.
    """
    found: dict[str, set[str]] = {}
    for path in sorted(directory.glob("*.yml")):
        for name in workflow_job_names(path.read_text(encoding="utf-8")):
            found.setdefault(name, set()).add(f".github/workflows/{path.name}")
    return {name: frozenset(found[name]) for name in required if name in found}


def _read(arg: str) -> object:
    text = sys.stdin.read() if arg == "-" else Path(arg).read_text(encoding="utf-8")
    return json.loads(text)


FLAGS = (
    "--checks-json",
    "--workflow-runs-json",
    "--workflows-dir",
    "--expected-sha",
    "--expected-app-id",
    "--expected-app-slug",
)


def _parse(argv: list[str]) -> dict[str, str] | None:
    """Each flag exactly once, any order, each followed by a value; else None."""
    if len(argv) != 2 * len(FLAGS):
        return None
    pairs = dict(zip(argv[0::2], argv[1::2]))
    return pairs if sorted(pairs) == sorted(FLAGS) else None


def main(argv: list[str]) -> int:
    if argv in (["--list-required"], ["--list-required", "--"]):
        print("\n".join(REQUIRED))
        return 0
    pairs = _parse(argv)
    if pairs is None:
        print("usage: verify_required_checks.py " + " ".join(f"{f} X" for f in FLAGS) + "  |  --list-required", file=sys.stderr)
        return 2
    if [pairs["--checks-json"], pairs["--workflow-runs-json"]].count("-") > 1:
        print("verify_required_checks: bad input: only one input may be read from stdin", file=sys.stderr)
        return 2
    try:
        raw_app_id = pairs["--expected-app-id"]
        app_id = int(raw_app_id) if re.fullmatch(r"[0-9]+", raw_app_id) else None
        workflows_dir = Path(pairs["--workflows-dir"])
        if not workflows_dir.is_dir():
            raise InputError(f"workflows directory not found: {workflows_dir}")
        provenance = Provenance.build(
            app_id, pairs["--expected-app-slug"], _read(pairs["--workflow-runs-json"]), required_sources(workflows_dir)
        )
        ok, report = evaluate(_read(pairs["--checks-json"]), pairs["--expected-sha"], provenance)
    except (OSError, json.JSONDecodeError, InputError) as error:
        print(f"verify_required_checks: bad input: {error}", file=sys.stderr)
        return 2
    print("\n".join(report))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
