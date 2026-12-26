"""Tests for tools/verify_required_checks.py (HORO-3141 LG04-T01). Offline; nothing is deleted or signalled.

Fixtures model the real GitHub REST shapes (a check run has ``app.{id,slug}`` and ``check_suite.id``; a
workflow run has ``path`` and ``check_suite_id``) with clearly synthetic ids. Where a CLI case needs files
they are written to a fresh directory that is kept afterwards; stdin is used wherever one input suffices.
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tools import verify_required_checks as v

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
SCRIPT = ROOT / "tools" / "verify_required_checks.py"
SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "fedcba9876543210fedcba9876543210fedcba98"
APP_ID, APP_SLUG = 424242, "synthetic-actions"  # synthetic: the repository does not pin the real app
CI_SUITE, CODEQL_SUITE, OTHER_SUITE = 7001, 7002, 7003
CI = ".github/workflows/ci.yml"
CODEQL = ".github/workflows/codeql.yml"
OTHER = ".github/workflows/phase0-ci.yml"
EVENT, BRANCH, REPO = "push", "main", "example-owner/example-repo"  # synthetic expectations for the fixtures
CI_NAMES = {n for n in v.REQUIRED if not n.startswith("Analyze")}


def suite_for(name: str) -> int:
    return CI_SUITE if name in CI_NAMES else CODEQL_SUITE


def run(name, conclusion="success", status="completed", run_id=1, sha=SHA, app=(APP_ID, APP_SLUG), suite="auto", **extra):
    record = {"name": name, "status": status, "conclusion": conclusion, "id": run_id}
    if sha is not None:
        record["head_sha"] = sha
    if app is not None:
        record["app"] = {"id": app[0], "slug": app[1]}
    if suite == "auto":
        suite = suite_for(name)
    if suite is not None:
        record["check_suite"] = {"id": suite}
    record.update(extra)
    return record


def all_green():
    return [run(name, run_id=100 + i) for i, name in enumerate(v.REQUIRED)]


def wf_run(run_id, path, suite, sha=SHA, event=EVENT, branch=BRANCH, repo=REPO):
    record = {"id": run_id, "path": path, "head_sha": sha, "check_suite_id": suite}
    if event is not None:
        record["event"] = event
    if branch is not None:
        record["head_branch"] = branch
    record["head_repository"] = {"full_name": repo} if repo is not None else {}
    return record


def listing(key, items):
    """The API object shape: all pages merged, with the matching total_count."""
    items = list(items)
    return {"total_count": len(items), key: items}


def workflow_runs(extra=()):
    return listing("workflow_runs", [wf_run(1, CI, CI_SUITE), wf_run(2, CODEQL, CODEQL_SUITE), *extra])


def sources():
    return v.REQUIRED_SOURCES


def prov(wf=None, app_id=APP_ID, slug=APP_SLUG, src=None, event=EVENT, branch=BRANCH, repo=REPO):
    if isinstance(wf, list):
        wf = listing("workflow_runs", wf)
    return v.Provenance.build(
        app_id, slug, workflow_runs() if wf is None else wf, sources() if src is None else src, event, branch, repo
    )


def evaluate(document, sha=SHA, provenance=None):
    if isinstance(document, list):
        document = listing("check_runs", document)
    return v.evaluate(document, sha, provenance or prov())


class Decision(unittest.TestCase):
    def test_seven_required_checks_from_the_trusted_source_pass(self):
        ok, report = evaluate(all_green())
        self.assertTrue(ok, report)
        self.assertEqual(report, [f"PASS {name}" for name in v.REQUIRED])

    def test_the_pinned_sources_match_the_real_workflow_files(self):
        self.assertEqual({n: set(p) for n, p in sources().items()}, {n: {CI if n in CI_NAMES else CODEQL} for n in v.REQUIRED})
        v.check_workflow_contract(WORKFLOWS)
        self.assertEqual(v.required_sources(WORKFLOWS), dict(v.REQUIRED_SOURCES))

    def test_accepts_the_api_object_shape_with_a_matching_total_count(self):
        self.assertTrue(evaluate({"total_count": 7, "check_runs": all_green()})[0])

    def test_a_missing_required_check_fails_and_names_it(self):
        ok, report = evaluate([r for r in all_green() if r["name"] != "Analyze (rust)"])
        self.assertFalse(ok)
        self.assertIn("FAIL Analyze (rust): missing (no check run recorded for this commit)", report)
        self.assertEqual(sum(line.startswith("FAIL") for line in report), 1)

    def test_a_check_still_running_fails_and_names_it(self):
        runs = all_green()
        runs[3] = run("cargo build & test (macos-latest)", None, status="in_progress", run_id=103)
        ok, report = evaluate(runs)
        self.assertFalse(ok)
        self.assertIn("FAIL cargo build & test (macos-latest): not finished (status=in_progress)", report)

    def test_every_non_success_conclusion_fails(self):
        for conclusion in ("failure", "cancelled", "skipped", "neutral", "timed_out", "action_required", None):
            with self.subTest(conclusion=conclusion):
                runs = all_green()
                runs[0] = run("cargo fmt", conclusion, run_id=100)
                ok, report = evaluate(runs)
                self.assertFalse(ok)
                self.assertIn(f"FAIL cargo fmt: conclusion={conclusion}", report)

    def test_a_commit_with_no_ci_record_fails_every_required_check(self):
        for empty in ([], {"total_count": 0, "check_runs": []}):
            ok, report = evaluate(empty)
            self.assertFalse(ok)
            self.assertTrue(len(report) == 7 and all(line.startswith("FAIL") and "missing" in line for line in report))

    def test_checks_that_are_not_required_are_ignored_whatever_their_source(self):
        runs = all_green() + [
            run("two-principal harness (disposable container)", "failure", run_id=900, app=(1, "other"), suite=None),
            run("SonarCloud Code Analysis", "failure", run_id=901, sha=OTHER_SHA, app=None, suite=None),
        ]
        self.assertTrue(evaluate(runs)[0])


class RerunOrdering(unittest.TestCase):
    """The highest check-run id decides, so a queued rerun with null timestamps is never skipped."""

    def with_rerun(self, old, new):
        runs = all_green()
        runs[0] = old
        runs.append(new)
        return evaluate(runs)

    def test_older_failure_then_newer_success_passes(self):
        self.assertTrue(self.with_rerun(run("cargo fmt", "failure", run_id=10), run("cargo fmt", "success", run_id=11))[0])

    def test_older_success_then_newer_failure_fails(self):
        ok, report = self.with_rerun(run("cargo fmt", "success", run_id=10), run("cargo fmt", "failure", run_id=11))
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: conclusion=failure", report)

    def test_newer_queued_rerun_with_null_timestamps_fails_after_an_older_success(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2026-12-25T09:00:00Z", started_at="2026-12-25T08:59:00Z"),
            run("cargo fmt", None, status="queued", run_id=11, started_at=None, completed_at=None),
        )
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: not finished (status=queued)", report)

    def test_newer_in_progress_rerun_with_null_timestamps_fails(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2026-12-25T09:00:00Z"),
            run("cargo fmt", None, status="in_progress", run_id=11, started_at=None, completed_at=None),
        )
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: not finished (status=in_progress)", report)

    def test_ordering_ignores_misleading_timestamps(self):
        self.assertFalse(
            self.with_rerun(
                run("cargo fmt", "success", run_id=10, completed_at="2099-01-01T00:00:00Z"),
                run("cargo fmt", "failure", run_id=11, completed_at="2026-01-01T00:00:00Z"),
            )[0]
        )
        self.assertTrue(
            self.with_rerun(
                run("cargo fmt", "failure", run_id=10, completed_at="2099-01-01T00:00:00Z"),
                run("cargo fmt", "success", run_id=11, completed_at="2026-01-01T00:00:00Z"),
            )[0]
        )

    def test_older_queued_run_then_newer_success_passes(self):
        self.assertTrue(
            self.with_rerun(run("cargo fmt", None, status="queued", run_id=10, started_at=None, completed_at=None), run("cargo fmt", "success", run_id=11))[0]
        )

    def test_list_order_does_not_matter(self):
        runs = all_green() + [run("cargo fmt", "failure", run_id=50)]
        for ordering in (runs, list(reversed(runs))):
            self.assertTrue(evaluate(ordering)[0])


class ExpectedSha(unittest.TestCase):
    def test_a_required_run_for_another_sha_is_rejected_and_never_counts(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "success", run_id=100, sha=OTHER_SHA)
        ok, report = evaluate(runs)
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: run 100 is for head_sha=") for line in report), report)

    def test_a_foreign_run_is_never_ignored_even_when_a_correct_run_exists(self):
        ok, report = evaluate(all_green() + [run("cargo fmt", "success", run_id=500, sha=OTHER_SHA)])
        self.assertFalse(ok)
        self.assertTrue(any("is for head_sha" in line for line in report))

    def test_a_required_run_without_a_head_sha_is_rejected(self):
        runs = all_green()
        runs[2] = run("cargo build & test (ubuntu-latest)", run_id=102, sha=None)
        ok, report = evaluate(runs)
        self.assertFalse(ok)
        self.assertTrue(any("head_sha=None" in line for line in report), report)

    def test_the_expected_sha_must_be_a_full_lowercase_commit_id(self):
        for bad in (None, "", "abc123", SHA.upper(), SHA[:39], SHA + "0", "g" * 40, 7):
            with self.subTest(bad=bad), self.assertRaises(v.InputError):
                evaluate(all_green(), sha=bad)


class SourceProvenance(unittest.TestCase):
    """A same-name, same-head check from the wrong App or workflow must not satisfy a required check."""

    def test_same_name_success_from_the_wrong_app_id_is_rejected(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "success", run_id=100, app=(999, APP_SLUG))
        ok, report = evaluate(runs)
        self.assertFalse(ok)
        self.assertIn(f"FAIL cargo fmt: source rejected: run 100 was produced by app 999/{APP_SLUG}, expected {APP_ID}/{APP_SLUG}", report)

    def test_same_name_success_from_the_wrong_app_slug_is_rejected(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "success", run_id=100, app=(APP_ID, "lookalike"))
        self.assertTrue(any("source rejected" in line for line in evaluate(runs)[1]))

    def test_a_newer_wrong_app_success_cannot_replace_a_failed_trusted_run(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "failure", run_id=100)
        runs.append(run("cargo fmt", "success", run_id=500, app=(999, "lookalike")))
        ok, report = evaluate(runs)
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: source rejected") for line in report))

    def test_a_wrong_source_run_is_never_ignored_when_a_trusted_run_also_exists(self):
        ok, report = evaluate(all_green() + [run("cargo fmt", "success", run_id=500, app=(999, "lookalike"))])
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: source rejected") for line in report))

    def test_same_name_from_the_wrong_workflow_is_rejected(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "success", run_id=100, suite=OTHER_SUITE)
        wf = workflow_runs([wf_run(3, OTHER, OTHER_SUITE)])
        ok, report = evaluate(runs, provenance=prov(wf))
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: source rejected: run 100 belongs to workflow") and OTHER in line for line in report), report)

    def test_a_suite_whose_workflow_run_is_for_another_sha_is_not_verified(self):
        wf = [dict(w, head_sha=OTHER_SHA) if w["path"] == CI else w for w in workflow_runs()["workflow_runs"]]
        ok, report = evaluate(all_green(), provenance=prov(wf))
        self.assertFalse(ok)
        self.assertTrue(any("NOT_VERIFIED provenance" in line and "no workflow run for check suite" in line for line in report))

    def test_missing_provenance_fields_are_not_verified_and_fail(self):
        cases = {
            "no app": dict(app=None),
            "no app slug": dict(app=(APP_ID, None)),
            "no check suite": dict(suite=None),
        }
        for label, kwargs in cases.items():
            with self.subTest(label=label):
                runs = all_green()
                record = run("cargo fmt", "success", run_id=100, **kwargs)
                if label == "no app slug":
                    record["app"] = {"id": APP_ID}
                runs[0] = record
                ok, report = evaluate(runs)
                self.assertFalse(ok)
                self.assertTrue(any(line.startswith("FAIL cargo fmt: NOT_VERIFIED provenance") for line in report), report)

    def test_a_check_with_no_workflow_run_for_its_suite_is_not_verified(self):
        wf = [w for w in workflow_runs()["workflow_runs"] if w["path"] != CODEQL]
        ok, report = evaluate(all_green(), provenance=prov(wf))
        self.assertFalse(ok)
        self.assertEqual(sum("NOT_VERIFIED provenance" in line for line in report), 3)

    def test_a_required_check_no_workflow_file_defines_is_not_verified(self):
        src = {n: p for n, p in sources().items() if n != "cargo clippy"}  # the tool pins no source for this name
        ok, report = evaluate(all_green(), provenance=prov(src=src))
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo clippy: NOT_VERIFIED provenance") and "no expected workflow pinned" in line for line in report))

    def test_the_workflow_event_branch_and_repository_must_match(self):
        cases = {
            "pull_request event": wf_run(1, CI, CI_SUITE, event="pull_request"),
            "other branch": wf_run(1, CI, CI_SUITE, branch="feature/x"),
            "fork repository": wf_run(1, CI, CI_SUITE, repo="someone-else/example-repo"),
            "no event field": wf_run(1, CI, CI_SUITE, event=None),
            "no head_branch field": wf_run(1, CI, CI_SUITE, branch=None),
            "no head_repository field": wf_run(1, CI, CI_SUITE, repo=None),
        }
        for label, bad in cases.items():
            with self.subTest(label=label):
                ok, report = evaluate(all_green(), provenance=prov([bad, wf_run(2, CODEQL, CODEQL_SUITE)]))
                self.assertFalse(ok)
                failing = [line for line in report if line.startswith("FAIL")]
                self.assertEqual(len(failing), 4, report)  # the four ci.yml checks
                self.assertTrue(all("NOT_VERIFIED provenance" in line and "no workflow run for check suite" in line for line in failing))

    def test_a_trusted_event_run_in_the_same_suite_still_counts_next_to_an_untrusted_one(self):
        wf = workflow_runs([wf_run(9, CI, CI_SUITE, event="pull_request", branch="feature/x", repo="someone-else/example-repo")])
        self.assertTrue(evaluate(all_green(), provenance=prov(wf))[0])

    def test_the_provenance_expectation_is_required_and_validated(self):
        for bad in (None, "", "  ", 3):
            with self.subTest(event=bad), self.assertRaises(v.InputError):
                prov(event=bad)
            with self.subTest(branch=bad), self.assertRaises(v.InputError):
                prov(branch=bad)
        for bad in (None, "", "no-slash", "a/b/c", "a b/c", 5):
            with self.subTest(repo=bad), self.assertRaises(v.InputError):
                prov(repo=bad)
        for bad_id in (None, "424242", True, 0, -1, 1.5):
            with self.subTest(app_id=bad_id), self.assertRaises(v.InputError):
                prov(app_id=bad_id)
        for bad_slug in (None, "", "   ", 7):
            with self.subTest(slug=bad_slug), self.assertRaises(v.InputError):
                prov(slug=bad_slug)
        with self.assertRaises(v.InputError):
            v.evaluate(all_green(), SHA, None)

    def test_malformed_workflow_run_documents_fail_closed(self):
        bad_documents = [
            "x", [1], {"workflow_runs": [], "total_count": 3}, {"workflow_runs": []},
            [{"id": "1", "path": CI, "head_sha": SHA, "check_suite_id": 1}],
            [{"id": 1, "path": 5, "head_sha": SHA, "check_suite_id": 1}],
            [{"id": 1, "path": CI, "head_sha": SHA, "check_suite_id": "7"}],
            [{"id": 1, "path": CI, "head_sha": SHA}],
            [{"id": 1, "path": CI, "head_sha": SHA, "check_suite_id": 1}, {"id": 1, "path": CI, "head_sha": SHA, "check_suite_id": 2}],
        ]
        for document in bad_documents:
            with self.subTest(document=str(document)[:50]), self.assertRaises(v.InputError):
                prov(wf=document)


class MalformedInput(unittest.TestCase):
    def test_malformed_documents_are_input_errors_not_passes(self):
        for bad in ("not a list", 3, {"check_runs": "x"}, [1, 2], None):
            with self.subTest(bad=bad), self.assertRaises(v.InputError):
                evaluate(bad)

    def test_an_object_without_total_count_fails_closed(self):
        with self.assertRaises(v.InputError):
            evaluate({"check_runs": all_green()})

    def test_malformed_run_ids_fail_closed(self):
        for bad_id in (None, "7", True, 1.5, 0, -3, [], {}):
            with self.subTest(run_id=bad_id), self.assertRaises(v.InputError):
                evaluate(all_green() + [run("cargo fmt", run_id=bad_id)])

    def test_a_run_without_an_id_fails_closed(self):
        record = run("cargo fmt")
        del record["id"]
        with self.assertRaises(v.InputError):
            evaluate(all_green() + [record])

    def test_duplicate_run_ids_fail_closed(self):
        with self.assertRaises(v.InputError):
            evaluate(all_green() + [run("cargo fmt", "failure", run_id=100)])

    def test_a_truncated_document_fails_closed(self):
        for total in (8, 100, 0, "7", True, None, 7.0):
            with self.subTest(total=total), self.assertRaises(v.InputError):
                evaluate({"total_count": total, "check_runs": all_green()})


class DirectExits(unittest.TestCase):
    """Real process exits. Files go in one fresh, kept directory per case; nothing is deleted."""

    def invoke(self, checks, workflow_runs_doc=None, sha=SHA, app_id=str(APP_ID), slug=APP_SLUG, workflows=WORKFLOWS, drop=None,
               event=EVENT, branch=BRANCH, repo=REPO):
        work = Path(tempfile.mkdtemp(prefix="libra-required-checks-"))
        paths = {}
        if isinstance(checks, list):
            checks = listing("check_runs", checks)
        for key, doc in (("checks", checks), ("wf", workflow_runs() if workflow_runs_doc is None else workflow_runs_doc)):
            paths[key] = work / f"{key}.json"
            paths[key].write_text(doc if isinstance(doc, str) else json.dumps(doc), encoding="utf-8")
        argv = {
            "--checks-json": str(paths["checks"]), "--workflow-runs-json": str(paths["wf"]), "--workflows-dir": str(workflows),
            "--expected-sha": sha, "--expected-app-id": app_id, "--expected-app-slug": slug,
            "--expected-event": event, "--expected-branch": branch, "--expected-repo": repo,
        }
        if drop:
            argv.pop(drop)
        flat = [item for pair in argv.items() for item in pair]
        return subprocess.run([sys.executable, "-I", str(SCRIPT), *flat], capture_output=True, text=True, check=False)

    def test_exit_two_for_a_bare_list_checks_document_no_traceback(self):
        done = self.invoke(json.dumps(all_green()))  # no total_count: a truncated page would be undetectable
        self.assertEqual(done.returncode, 2, done.stderr)
        self.assertNotIn("Traceback", done.stderr)

    def test_exit_two_for_a_bare_list_workflow_runs_document(self):
        done = self.invoke(all_green(), workflow_runs_doc=json.dumps(workflow_runs()["workflow_runs"]))
        self.assertEqual(done.returncode, 2, done.stderr)
        self.assertNotIn("Traceback", done.stderr)

    def test_exit_two_not_a_traceback_for_odd_inputs(self):
        bad_repo = workflow_runs()
        bad_repo["workflow_runs"][0]["head_repository"] = "x"
        for label, kwargs in (
            ("non-dict head_repository", {"workflow_runs_doc": bad_repo}),
            ("deeply nested json", {"workflow_runs_doc": "[" * 100000}),
            ("over-long app id digits", {"app_id": "9" * 5000}),
        ):
            with self.subTest(label):
                done = self.invoke(all_green(), **kwargs)
                self.assertEqual(done.returncode, 2, done.stderr)
                self.assertNotIn("Traceback", done.stderr)

    def test_exit_zero_for_the_trusted_positive(self):
        done = self.invoke(all_green())
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.count("PASS "), 7)

    def test_exit_one_for_a_same_name_wrong_app_success(self):
        runs = all_green()
        runs[0] = run("cargo fmt", run_id=100, app=(999, "lookalike"))
        done = self.invoke(runs)
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertIn("FAIL cargo fmt: source rejected", done.stdout)

    def test_exit_one_for_missing_provenance_and_it_says_not_verified(self):
        runs = [run(r["name"], run_id=r["id"], app=None, suite=None) for r in all_green()]
        done = self.invoke(runs)
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertEqual(done.stdout.count("NOT_VERIFIED provenance"), 7)

    def test_exit_one_for_a_queued_rerun_with_null_timestamps(self):
        done = self.invoke(all_green() + [run("cargo fmt", None, status="queued", run_id=900, started_at=None, completed_at=None)])
        self.assertEqual(done.returncode, 1)
        self.assertIn("FAIL cargo fmt: not finished (status=queued)", done.stdout)

    def test_exit_one_when_the_runs_belong_to_another_commit(self):
        done = self.invoke(all_green(), sha=OTHER_SHA)
        self.assertEqual(done.returncode, 1)
        self.assertEqual(done.stdout.count("is for head_sha"), 7)

    def test_exit_two_when_an_expectation_is_missing_or_invalid(self):
        for flag in ("--expected-sha", "--expected-app-id", "--expected-app-slug", "--workflows-dir", "--workflow-runs-json",
                     "--expected-event", "--expected-branch", "--expected-repo"):
            with self.subTest(missing=flag):
                done = self.invoke(all_green(), drop=flag)
                self.assertEqual(done.returncode, 2)
                self.assertIn("usage", done.stderr)
        for kwargs in (dict(sha="abc"), dict(app_id="abc"), dict(app_id="-1"), dict(app_id="0"), dict(slug=" "), dict(workflows=Path("/nonexistent/wf")),
                       dict(event=" "), dict(branch=" "), dict(repo="no-slash"), dict(repo="a/b/c")):
            with self.subTest(kwargs=kwargs):
                done = self.invoke(all_green(), **kwargs)
                self.assertEqual(done.returncode, 2, done.stdout)
                self.assertNotIn("Traceback", done.stderr)

    def test_exit_two_cleanly_for_malformed_documents(self):
        for checks in ("oops", "[]]", json.dumps("a string"), json.dumps(all_green() + [run("cargo fmt", run_id="12")]),
                       json.dumps({"total_count": 99, "check_runs": all_green()})):
            with self.subTest(checks=checks[:40]):
                done = self.invoke(checks)
                self.assertEqual(done.returncode, 2, done.stdout)
                self.assertNotIn("Traceback", done.stderr)
                self.assertIn("bad input", done.stderr)
        done = self.invoke(all_green(), workflow_runs_doc="not json")
        self.assertEqual(done.returncode, 2)

    def test_exit_two_when_both_inputs_would_read_stdin(self):
        done = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", "-", "--workflow-runs-json", "-", "--workflows-dir", str(WORKFLOWS),
             "--expected-sha", SHA, "--expected-app-id", str(APP_ID), "--expected-app-slug", APP_SLUG,
             "--expected-event", EVENT, "--expected-branch", BRANCH, "--expected-repo", REPO],
            input="[]", capture_output=True, text=True, check=False,
        )
        self.assertEqual(done.returncode, 2)

    def test_stdin_for_one_input_works(self):
        work = Path(tempfile.mkdtemp(prefix="libra-required-checks-")) / "wf.json"
        work.write_text(json.dumps(workflow_runs()), encoding="utf-8")
        done = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", "-", "--workflow-runs-json", str(work), "--workflows-dir", str(WORKFLOWS),
             "--expected-sha", SHA, "--expected-app-id", str(APP_ID), "--expected-app-slug", APP_SLUG,
             "--expected-event", EVENT, "--expected-branch", BRANCH, "--expected-repo", REPO],
            input=json.dumps(listing("check_runs", all_green())), capture_output=True, text=True, check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_list_required_prints_the_seven_names(self):
        done = subprocess.run([sys.executable, "-I", str(SCRIPT), "--list-required"], capture_output=True, text=True, check=False)
        self.assertEqual(done.stdout.splitlines(), list(v.REQUIRED))


class CrossSuite(unittest.TestCase):
    """The highest-id rule is per check suite: a newer success in another suite never masks an older failure."""

    LATER_SUITE = 7010

    def two_suites(self, old_conclusion, new_conclusion, later_path=CI):
        runs = [r for r in all_green() if r["name"] != "cargo fmt"]
        runs.append(run("cargo fmt", old_conclusion, run_id=100, suite=CI_SUITE))
        runs.append(run("cargo fmt", new_conclusion, run_id=900, suite=self.LATER_SUITE))
        wf = workflow_runs([wf_run(5, later_path, self.LATER_SUITE)])
        return evaluate(runs, provenance=prov(wf))

    def test_an_older_failed_suite_is_not_masked_by_a_newer_successful_suite(self):
        ok, report = self.two_suites("failure", "success")
        self.assertFalse(ok)
        self.assertIn(f"FAIL cargo fmt: conclusion=failure [check suite {CI_SUITE} of 2 accepted suites]", report)

    def test_a_newer_failed_suite_fails_even_after_an_older_successful_suite(self):
        ok, report = self.two_suites("success", "failure")
        self.assertFalse(ok)
        self.assertIn(f"FAIL cargo fmt: conclusion=failure [check suite {self.LATER_SUITE} of 2 accepted suites]", report)

    def test_both_accepted_suites_succeeding_passes(self):
        self.assertTrue(self.two_suites("success", "success")[0])

    def test_a_queued_run_in_another_accepted_suite_fails(self):
        runs = all_green() + [run("cargo fmt", None, status="queued", run_id=900, suite=self.LATER_SUITE, started_at=None, completed_at=None)]
        ok, report = evaluate(runs, provenance=prov(workflow_runs([wf_run(5, CI, self.LATER_SUITE)])))
        self.assertFalse(ok)
        self.assertTrue(any("not finished (status=queued)" in line and "accepted suites" in line for line in report), report)

    def test_a_same_suite_rerun_still_passes_after_an_older_failure(self):
        runs = [r for r in all_green() if r["name"] != "cargo fmt"] + [
            run("cargo fmt", "failure", run_id=100), run("cargo fmt", "success", run_id=200)]
        self.assertTrue(evaluate(runs)[0])

    def test_a_second_suite_owned_by_another_workflow_is_rejected_not_averaged_in(self):
        ok, report = self.two_suites("success", "success", later_path=OTHER)
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: source rejected") for line in report))


class PinnedContract(unittest.TestCase):
    """A commit under test cannot widen the allowlist by adding a workflow that defines a required name."""

    def tree(self, extra=None, drop=None):
        work = Path(tempfile.mkdtemp(prefix="libra-contract-tree-"))
        for path in WORKFLOWS.glob("*.yml"):
            if drop and path.name == drop:
                continue
            (work / path.name).write_text(path.read_text(encoding="utf-8"), encoding="utf-8")
        for name, text in (extra or {}).items():
            (work / name).write_text(text, encoding="utf-8")
        return work

    EVIL = "jobs:\n  fmt:\n    name: cargo fmt\n    runs-on: ubuntu-latest\n"

    def test_the_real_workflows_match_the_pinned_contract(self):
        v.check_workflow_contract(WORKFLOWS)

    def test_a_second_workflow_defining_a_required_name_is_an_input_error(self):
        with self.assertRaises(v.InputError) as caught:
            v.check_workflow_contract(self.tree(extra={"evil.yml": self.EVIL}))
        self.assertIn("cargo fmt", str(caught.exception))
        self.assertIn("evil.yml", str(caught.exception))

    def test_a_removed_or_renamed_definition_is_an_input_error(self):
        with self.assertRaises(v.InputError):
            v.check_workflow_contract(self.tree(drop="codeql.yml"))

    def test_the_pinned_mapping_does_not_follow_the_directory(self):
        wide = v.required_sources(self.tree(extra={"evil.yml": self.EVIL}))
        self.assertEqual(wide["cargo fmt"], frozenset({CI, ".github/workflows/evil.yml"}))
        self.assertEqual(v.REQUIRED_SOURCES["cargo fmt"], frozenset({CI}), "the pin is code, not derived from the tree under test")
        runs = [r for r in all_green() if r["name"] != "cargo fmt"] + [run("cargo fmt", "success", run_id=100, suite=OTHER_SUITE)]
        wf = workflow_runs([wf_run(3, ".github/workflows/evil.yml", OTHER_SUITE)])
        ok, report = evaluate(runs, provenance=prov(wf))
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: source rejected") for line in report), report)

    def test_the_cli_exits_two_on_a_widened_contract_and_one_for_nothing_else(self):
        done = DirectExits().invoke(all_green(), workflows=self.tree(extra={"evil.yml": self.EVIL}))
        self.assertEqual(done.returncode, 2, done.stdout)
        self.assertIn("workflow contract differs from the pinned one", done.stderr)
        self.assertNotIn("Traceback", done.stderr)

    def test_the_pin_covers_exactly_the_seven_required_names(self):
        self.assertEqual(set(v.REQUIRED_SOURCES), set(v.REQUIRED))


class WorkflowDrift(unittest.TestCase):
    """Required names must be exactly what the workflows produce, so a renamed job cannot silently turn a
    required check into a permanently missing one (or the reverse)."""

    def test_the_required_names_are_defined_by_ci_and_codeql_workflows(self):
        defined = v.workflow_names_in(WORKFLOWS)
        missing = [name for name in v.REQUIRED if name not in defined]
        self.assertEqual(missing, [], f"required check names no workflow defines: {missing}; defined: {sorted(defined)}")

    def test_each_required_name_is_defined_by_exactly_one_workflow_file(self):
        for name, paths in v.required_sources(WORKFLOWS).items():
            self.assertEqual(len(paths), 1, f"{name} is defined by {sorted(paths)}; a same-name job in a second workflow would blur the source pin")

    def test_the_parser_expands_inline_matrices_and_keeps_literals(self):
        text = "name: X\njobs:\n  a:\n    name: literal job\n    runs-on: u\n  b:\n    name: build (${{ matrix.os }})\n    strategy:\n      matrix:\n        os: [one, two]\n"
        self.assertEqual(v.workflow_job_names(text), {"literal job", "build (one)", "build (two)"})

    def test_required_sources_maps_names_to_workflow_paths_and_omits_unknown_names(self):
        work = Path(tempfile.mkdtemp(prefix="libra-required-sources-"))
        (work / "a.yml").write_text("jobs:\n  x:\n    name: cargo fmt\n", encoding="utf-8")
        (work / "b.yml").write_text("jobs:\n  y:\n    name: cargo fmt\n", encoding="utf-8")
        mapping = v.required_sources(work, ("cargo fmt", "cargo clippy"))
        self.assertEqual(mapping, {"cargo fmt": frozenset({".github/workflows/a.yml", ".github/workflows/b.yml"})})


if __name__ == "__main__":
    unittest.main()
