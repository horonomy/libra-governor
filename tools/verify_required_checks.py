#!/usr/bin/env python3
"""Decide whether every required check for one exact commit succeeded, from the right source.

HORO-3141 LG04-T01. Offline decision logic only: it reads the check-run list GitHub
returns for a commit plus the workflow runs for the same commit and says PASS or FAIL per
required check. It does no network access: the ``verify-tests`` job of
``.github/workflows/release.yml`` fetches the data through ``scripts/verify-release-checks.sh``
and feeds it here. This file is the proof logic; the fetch and the wiring live there.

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
- The producing workflow file of each required check is PINNED IN THIS CODE (``REQUIRED_SOURCES``),
  not derived from the commit under test: a commit that adds a workflow defining a required name
  must not be able to widen its own allowlist. ``--workflows-dir`` is only a drift check
  (``check_workflow_contract``): if the checkout does not define each required name in exactly its
  pinned file, or any other workflow file also defines it, the tool exits 2. Run this tool from
  trusted code (a pinned or default-branch copy), not from the tag or branch under test.
- A check run is accepted only if its check suite belongs to a workflow run that matches ALL of:
  the pinned file ``path``, ``head_sha`` == the expected sha, ``event`` == ``--expected-event``,
  ``head_branch`` == ``--expected-branch`` and ``head_repository.full_name`` == ``--expected-repo``
  (join: ``check_run.check_suite.id == workflow_run.check_suite_id``). Workflow runs missing those
  fields never match, so the check is ``NOT_VERIFIED provenance``.
- The producing GitHub App is NOT pinned anywhere in the repository. It is therefore a required
  input (``--expected-app-id`` and ``--expected-app-slug``), never a built-in default. The
  intended wiring takes both from the verifying job's own check run, so no identity is invented
  here. A required check run that lacks ``app.id``, ``app.slug``, ``check_suite.id`` or a matching
  workflow-run record is reported ``NOT_VERIFIED provenance`` and fails.

Rules (all fail closed):
- every required check must be present, finished and ``success`` for the expected sha from the
  expected app and workflow;
- a required-named run with a missing or different ``head_sha``, a wrong or missing producing
  app, a missing check suite, or a suite that does not belong to the expected workflow at the
  expected sha is rejected before it can count and fails that check; it is never ignored, even
  if a correct run for the same name also exists;
- a missing check, a check still running or queued, or any other conclusion fails and is named;
  an empty list (no CI record) fails every check;
- when a check ran more than once inside ONE check suite (a rerun), the run with the highest
  check-run id decides (ids exist on every run, queued included; timestamps are null until a run
  starts or finishes); the rule never crosses suites: when several accepted suites contain the
  check, the latest run in EVERY accepted suite must succeed, so a newer success in one suite cannot
  mask an older failure in another (fail closed; a success only in a later suite after a failed
  earlier one therefore also fails until a human or a new commit resolves it);
- every run needs a positive integer ``id`` (not a string, bool, float or missing), ids are
  unique, and a document whose ``total_count`` differs from the number of runs listed (a
  truncated page) is rejected, and so is a bare list (no total_count, so truncation is undetectable):
  input errors, exit 2;
- checks that are not required are ignored.

Transport limits: a re-run of one job was observed (PR #403, 2026-12-26) to keep the SAME check suite
with a new, higher check-run id; the per-suite rule above relies on that and stays fail-closed if a
suite assignment ever differs. ``commits/{sha}/check-runs``
defaults to ``filter=latest``; fetch with ``filter=all`` (every page) when all reruns must be visible.
Any same-sha run from another event or branch makes a check NOT_VERIFIED (deliberate), so the wiring must
pass the matching ``--expected-event`` and ``--expected-branch``.

Exit status: 0 all required checks succeeded with verified provenance, 1 at least one did not
(including NOT_VERIFIED provenance on a required run), 2 bad input or a missing or invalid
expectation (sha, app id, app slug, event, branch, repository) or a workflow contract that
differs from the pinned one.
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


CI_WORKFLOW = ".github/workflows/ci.yml"
CODEQL_WORKFLOW = ".github/workflows/codeql.yml"
#: Which workflow file may produce each required check. Pinned here on purpose (see the module docstring).
REQUIRED_SOURCES: dict[str, frozenset[str]] = {
    "cargo fmt": frozenset({CI_WORKFLOW}),
    "cargo clippy": frozenset({CI_WORKFLOW}),
    "cargo build & test (ubuntu-latest)": frozenset({CI_WORKFLOW}),
    "cargo build & test (macos-latest)": frozenset({CI_WORKFLOW}),
    "Analyze (actions)": frozenset({CODEQL_WORKFLOW}),
    "Analyze (python)": frozenset({CODEQL_WORKFLOW}),
    "Analyze (rust)": frozenset({CODEQL_WORKFLOW}),
}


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
    # Only the API object shape is accepted: a bare list carries no total_count, so a truncated page
    # (missing a newer failed or queued rerun) could not be detected.
    if not isinstance(document, dict) or not isinstance(document.get(key), list):
        raise InputError(f"expected an object with a {key} list and a total_count, not a bare list")
    total, document = document.get("total_count"), document[key]
    if not all(isinstance(r, dict) for r in document):
        raise InputError(f"every {what} entry must be an object")
    if isinstance(total, bool) or not isinstance(total, int) or total != len(document):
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
    event: str
    branch: str
    repo: str

    @staticmethod
    def build(
        app_id: object,
        app_slug: object,
        workflow_runs_document: object,
        sources: dict[str, frozenset[str]],
        event: object,
        branch: object,
        repo: object,
    ) -> "Provenance":
        if not _positive_int(app_id):
            raise InputError(f"expected app id must be a positive integer, got {app_id!r}")
        if not isinstance(app_slug, str) or not app_slug.strip():
            raise InputError("expected app slug must be a non-empty string")
        for label, value in (("event", event), ("branch", branch)):
            if not isinstance(value, str) or not value.strip():
                raise InputError(f"expected {label} must be a non-empty string")
        if not isinstance(repo, str) or not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
            raise InputError("expected repository must look like owner/name")
        runs = _list_of_dicts(workflow_runs_document, "workflow_runs", "workflow runs")
        for run in runs:
            if not isinstance(run.get("path"), str) or not isinstance(run.get("head_sha"), str):
                raise InputError(f"workflow run {run['id']} lacks a string path or head_sha")
            if not isinstance(run.get("head_repository"), dict):
                raise InputError(f"workflow run {run['id']} has no head_repository object")
            if not _positive_int(run.get("check_suite_id")):
                raise InputError(f"workflow run {run['id']} has a malformed check_suite_id: {run.get('check_suite_id')!r}")
        return Provenance(app_id, app_slug.strip(), tuple(runs), dict(sources), event.strip(), branch.strip(), repo)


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
    owners = [
        w
        for w in prov.workflow_runs
        if w["check_suite_id"] == suite["id"]
        and w["head_sha"] == sha
        and w.get("event") == prov.event
        and w.get("head_branch") == prov.branch
        and w["head_repository"].get("full_name") == prov.repo
    ]
    if not owners:
        return "NOT_VERIFIED", f"has no workflow run for check suite {suite['id']} at this commit from event={prov.event} branch={prov.branch} repo={prov.repo}"
    if not any(w["path"] in allowed for w in owners):
        paths = sorted({w["path"] for w in owners})
        return "rejected", f"belongs to workflow {paths}, expected {sorted(allowed)}"
    return None


def _latest_per_suite(runs: Iterable[dict]) -> dict[str, dict[int, dict]]:
    """For each check name, the highest-id run inside each check suite (the rule never crosses suites)."""
    best: dict[str, dict[int, dict]] = {}
    for run in runs:
        name = run.get("name")
        suite_id = run["check_suite"]["id"]
        group = best.setdefault(name, {})
        if suite_id not in group or run["id"] > group[suite_id]["id"]:
            group[suite_id] = run
    return best


def _verdict(run: dict) -> str | None:
    """None when the run counts as success, else the reason it does not."""
    if run.get("status") != "completed":
        return f"not finished (status={run.get('status')})"
    if run.get("conclusion") != "success":
        return f"conclusion={run.get('conclusion')}"
    return None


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
    latest = _latest_per_suite(clean)
    report: list[str] = []
    ok = True
    for name in required:
        groups = latest.get(name, {})
        if name in problems:
            report.append(f"FAIL {name}: {problems[name]}")
            ok = False
        elif not groups:
            report.append(f"FAIL {name}: missing (no check run recorded for this commit)")
            ok = False
        else:
            failures = [(sid, _verdict(run)) for sid, run in sorted(groups.items()) if _verdict(run)]
            if failures:
                sid, reason = failures[0]
                suffix = f" [check suite {sid} of {len(groups)} accepted suites]" if len(groups) > 1 else ""
                report.append(f"FAIL {name}: {reason}{suffix}")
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
    """Which workflow files under ``directory`` define each required name (``.github/workflows/<file>``).

    Descriptive only. The allowlist used for acceptance is ``REQUIRED_SOURCES``; this is what
    ``check_workflow_contract`` compares it against.
    """
    found: dict[str, set[str]] = {}
    for path in sorted(directory.glob("*.yml")):
        for name in workflow_job_names(path.read_text(encoding="utf-8")):
            found.setdefault(name, set()).add(f".github/workflows/{path.name}")
    return {name: frozenset(found[name]) for name in required if name in found}


def check_workflow_contract(
    directory: Path, pinned: dict[str, frozenset[str]] = REQUIRED_SOURCES, required: Iterable[str] = REQUIRED
) -> None:
    """Raise InputError unless every required name is defined by exactly its pinned workflow file(s).

    Catches a renamed job, a required name defined by a second workflow file, and a missing definition.
    """
    actual = required_sources(directory, required)
    problems = []
    for name in required:
        want = pinned.get(name)
        got = actual.get(name, frozenset())
        if want is None:
            problems.append(f"{name!r}: no pinned workflow source in this tool")
        elif got != want:
            problems.append(f"{name!r}: defined by {sorted(got)}, pinned {sorted(want)}")
    if problems:
        raise InputError("workflow contract differs from the pinned one: " + "; ".join(problems))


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
    "--expected-event",
    "--expected-branch",
    "--expected-repo",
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
        check_workflow_contract(workflows_dir)
        provenance = Provenance.build(
            app_id,
            pairs["--expected-app-slug"],
            _read(pairs["--workflow-runs-json"]),
            REQUIRED_SOURCES,
            pairs["--expected-event"],
            pairs["--expected-branch"],
            pairs["--expected-repo"],
        )
        ok, report = evaluate(_read(pairs["--checks-json"]), pairs["--expected-sha"], provenance)
    except (OSError, ValueError, RecursionError, AttributeError, TypeError) as error:  # ValueError covers JSON/Unicode/InputError
        print(f"verify_required_checks: bad input: {error}", file=sys.stderr)
        return 2
    print("\n".join(report))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
