"""Tests for tools/verify_required_checks.py (HORO-3141 LG04-T01). Offline; nothing is deleted or signalled.

The CLI cases feed the JSON through stdin, so they create no files. The single file-mode case
writes to a fresh directory that is kept afterwards.
"""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tools import verify_required_checks as v

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tools" / "verify_required_checks.py"
SHA = "0123456789abcdef0123456789abcdef01234567"
OTHER_SHA = "fedcba9876543210fedcba9876543210fedcba98"


def run(name: str, conclusion="success", status: str = "completed", run_id: int = 1, sha: str | None = SHA, **extra) -> dict:
    record = {"name": name, "status": status, "conclusion": conclusion, "id": run_id}
    if sha is not None:
        record["head_sha"] = sha
    record.update(extra)
    return record


def all_green() -> list[dict]:
    return [run(name, run_id=100 + i) for i, name in enumerate(v.REQUIRED)]


def cli(document, *args: str, sha: str | None = SHA) -> subprocess.CompletedProcess:
    argv = [sys.executable, "-I", str(SCRIPT), "--checks-json", "-"]
    if sha is not None:
        argv += ["--expected-sha", sha]
    argv += list(args)
    payload = document if isinstance(document, str) else json.dumps(document)
    return subprocess.run(argv, input=payload, capture_output=True, text=True, check=False)


class Decision(unittest.TestCase):
    def test_seven_required_checks_all_succeeding_for_the_expected_sha_passes(self):
        ok, report = v.evaluate(all_green(), SHA)
        self.assertTrue(ok, report)
        self.assertEqual(len(v.REQUIRED), 7)
        self.assertEqual(report, [f"PASS {name}" for name in v.REQUIRED])

    def test_accepts_the_api_object_shape_with_a_matching_total_count(self):
        self.assertTrue(v.evaluate({"total_count": 7, "check_runs": all_green()}, SHA)[0])

    def test_a_missing_required_check_fails_and_names_it(self):
        runs = [r for r in all_green() if r["name"] != "Analyze (rust)"]
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertIn("FAIL Analyze (rust): missing (no check run recorded for this commit)", report)
        self.assertEqual(sum(line.startswith("FAIL") for line in report), 1)

    def test_a_check_still_running_fails_and_names_it(self):
        runs = all_green()
        runs[3] = run("cargo build & test (macos-latest)", None, status="in_progress", run_id=103)
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertIn("FAIL cargo build & test (macos-latest): not finished (status=in_progress)", report)

    def test_every_non_success_conclusion_fails(self):
        for conclusion in ("failure", "cancelled", "skipped", "neutral", "timed_out", "action_required", None):
            with self.subTest(conclusion=conclusion):
                runs = all_green()
                runs[0] = run("cargo fmt", conclusion, run_id=100)
                ok, report = v.evaluate(runs, SHA)
                self.assertFalse(ok)
                self.assertIn(f"FAIL cargo fmt: conclusion={conclusion}", report)

    def test_a_commit_with_no_ci_record_fails_every_required_check(self):
        for empty in ([], {"total_count": 0, "check_runs": []}):
            ok, report = v.evaluate(empty, SHA)
            self.assertFalse(ok)
            self.assertEqual(len(report), 7)
            self.assertTrue(all(line.startswith("FAIL") and "missing" in line for line in report))

    def test_checks_that_are_not_required_are_ignored_even_for_another_sha(self):
        runs = all_green() + [
            run("two-principal harness (disposable container)", "failure", run_id=900),
            run("SonarCloud Code Analysis", "failure", run_id=901, sha=OTHER_SHA),
        ]
        ok, report = v.evaluate(runs, SHA)
        self.assertTrue(ok, report)


class RerunOrdering(unittest.TestCase):
    """The highest check-run id decides, so a queued rerun with null timestamps is never skipped."""

    def with_rerun(self, old: dict, new: dict):
        runs = all_green()
        runs[0] = old
        runs.append(new)
        return v.evaluate(runs, SHA)

    def test_an_older_failure_then_a_newer_success_passes(self):
        ok, _ = self.with_rerun(
            run("cargo fmt", "failure", run_id=10, completed_at="2026-12-25T09:00:00Z"),
            run("cargo fmt", "success", run_id=11, completed_at="2026-12-25T10:00:00Z"),
        )
        self.assertTrue(ok)

    def test_an_older_success_then_a_newer_failure_fails(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2026-12-25T09:00:00Z"),
            run("cargo fmt", "failure", run_id=11, completed_at="2026-12-25T10:00:00Z"),
        )
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: conclusion=failure", report)

    def test_a_newer_queued_rerun_with_null_timestamps_fails_even_after_an_older_success(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2026-12-25T09:00:00Z", started_at="2026-12-25T08:59:00Z"),
            run("cargo fmt", None, status="queued", run_id=11, started_at=None, completed_at=None),
        )
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: not finished (status=queued)", report)

    def test_a_newer_in_progress_rerun_with_null_timestamps_fails(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2026-12-25T09:00:00Z"),
            run("cargo fmt", None, status="in_progress", run_id=11, started_at=None, completed_at=None),
        )
        self.assertFalse(ok)
        self.assertIn("FAIL cargo fmt: not finished (status=in_progress)", report)

    def test_ordering_ignores_misleading_timestamps(self):
        ok, report = self.with_rerun(
            run("cargo fmt", "success", run_id=10, completed_at="2099-01-01T00:00:00Z"),
            run("cargo fmt", "failure", run_id=11, completed_at="2026-01-01T00:00:00Z"),
        )
        self.assertFalse(ok, "id 11 is the newer run whatever its timestamps say")
        ok, _ = self.with_rerun(
            run("cargo fmt", "failure", run_id=10, completed_at="2099-01-01T00:00:00Z"),
            run("cargo fmt", "success", run_id=11, completed_at="2026-01-01T00:00:00Z"),
        )
        self.assertTrue(ok)

    def test_an_older_queued_run_then_a_newer_success_passes(self):
        ok, _ = self.with_rerun(
            run("cargo fmt", None, status="queued", run_id=10, started_at=None, completed_at=None),
            run("cargo fmt", "success", run_id=11),
        )
        self.assertTrue(ok)

    def test_list_order_does_not_matter(self):
        runs = all_green() + [run("cargo fmt", "failure", run_id=50)]
        for ordering in (runs, list(reversed(runs))):
            ok, report = v.evaluate(ordering, SHA)
            self.assertTrue(ok, report)


class ExpectedSha(unittest.TestCase):
    def test_a_required_run_for_another_sha_is_rejected_and_never_counts(self):
        runs = all_green()
        runs[0] = run("cargo fmt", "success", run_id=100, sha=OTHER_SHA)
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertTrue(any(line.startswith("FAIL cargo fmt: run 100 is for head_sha=") for line in report), report)

    def test_a_foreign_success_cannot_stand_in_for_a_missing_check(self):
        runs = [r for r in all_green() if r["name"] != "Analyze (python)"] + [
            run("Analyze (python)", "success", run_id=500, sha=OTHER_SHA)
        ]
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertEqual(sum(line.startswith("FAIL") for line in report), 1)

    def test_a_foreign_run_is_never_ignored_even_when_a_correct_run_also_exists(self):
        runs = all_green() + [run("cargo fmt", "success", run_id=500, sha=OTHER_SHA)]
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertTrue(any("is for head_sha" in line for line in report))

    def test_a_required_run_without_a_head_sha_is_rejected(self):
        runs = all_green()
        runs[2] = run("cargo build & test (ubuntu-latest)", "success", run_id=102, sha=None)
        ok, report = v.evaluate(runs, SHA)
        self.assertFalse(ok)
        self.assertTrue(any("head_sha=None" in line for line in report), report)

    def test_the_expected_sha_is_required_and_must_be_a_full_lowercase_commit_id(self):
        for bad in (None, "", "abc123", SHA.upper(), SHA[:39], SHA + "0", "g" * 40, 7):
            with self.subTest(bad=bad), self.assertRaises(v.InputError):
                v.evaluate(all_green(), bad)


class MalformedInput(unittest.TestCase):
    def test_malformed_documents_are_input_errors_not_passes(self):
        for bad in ("not a list", 3, {"check_runs": "x"}, [1, 2], None):
            with self.subTest(bad=bad), self.assertRaises(v.InputError):
                v.evaluate(bad, SHA)

    def test_an_object_without_total_count_fails_closed(self):
        with self.assertRaises(v.InputError):
            v.evaluate({"check_runs": all_green()}, SHA)

    def test_malformed_run_ids_fail_closed(self):

        for bad_id in (None, "7", True, 1.5, 0, -3, [], {}):
            with self.subTest(run_id=bad_id), self.assertRaises(v.InputError):
                v.evaluate(all_green() + [run("cargo fmt", "success", run_id=bad_id)], SHA)

    def test_a_run_without_an_id_fails_closed(self):
        record = run("cargo fmt")
        del record["id"]
        with self.assertRaises(v.InputError):
            v.evaluate(all_green() + [record], SHA)

    def test_duplicate_run_ids_fail_closed(self):
        with self.assertRaises(v.InputError):
            v.evaluate(all_green() + [run("cargo fmt", "failure", run_id=100)], SHA)

    def test_a_truncated_document_fails_closed(self):
        for total in (8, 100, 0, "7", True, None, 7.0):
            with self.subTest(total=total), self.assertRaises(v.InputError):
                v.evaluate({"total_count": total, "check_runs": all_green()}, SHA)


class DirectExits(unittest.TestCase):
    def test_exit_zero_when_all_required_checks_succeed_for_the_expected_sha(self):
        done = cli(all_green())
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.count("PASS "), 7)

    def test_exit_one_and_names_listed_when_a_check_is_missing(self):
        done = cli([r for r in all_green() if r["name"] != "cargo clippy"])
        self.assertEqual(done.returncode, 1)
        self.assertIn("FAIL cargo clippy: missing", done.stdout)

    def test_exit_one_for_a_queued_rerun_with_null_timestamps(self):
        runs = all_green() + [run("cargo fmt", None, status="queued", run_id=900, started_at=None, completed_at=None)]
        done = cli(runs)
        self.assertEqual(done.returncode, 1)
        self.assertIn("FAIL cargo fmt: not finished (status=queued)", done.stdout)

    def test_exit_one_when_the_runs_belong_to_another_commit(self):
        done = cli(all_green(), sha=OTHER_SHA)
        self.assertEqual(done.returncode, 1)
        self.assertEqual(done.stdout.count("is for head_sha"), 7)

    def test_exit_two_without_or_with_a_bad_expected_sha(self):
        for sha in (None, "abc", SHA.upper()):
            with self.subTest(sha=sha):
                done = cli(all_green(), sha=sha)
                self.assertEqual(done.returncode, 2)
                self.assertNotIn("Traceback", done.stderr)

    def test_exit_two_cleanly_for_malformed_json_documents_and_run_ids(self):
        bad_inputs = [
            "oops",
            "[]]",
            json.dumps("a string"),
            json.dumps(all_green() + [run("cargo fmt", run_id="12")]),
            json.dumps({"total_count": 99, "check_runs": all_green()}),
        ]
        for payload in bad_inputs:
            with self.subTest(payload=payload[:40]):
                done = cli(payload)
                self.assertEqual(done.returncode, 2, done.stdout)
                self.assertNotIn("Traceback", done.stderr)
                self.assertIn("bad input", done.stderr)

    def test_exit_two_for_an_unreadable_file_and_for_bad_usage(self):
        missing = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", "/nonexistent/checks.json", "--expected-sha", SHA],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(missing.returncode, 2)
        for argv in ([], ["--checks-json", "-"], ["--expected-sha", SHA], ["--checks-json", "-", "--expected-sha"]):
            with self.subTest(argv=argv):
                done = subprocess.run([sys.executable, "-I", str(SCRIPT), *argv], input="[]", capture_output=True, text=True, check=False)
                self.assertEqual(done.returncode, 2)

    def test_file_mode_reads_a_fixture_from_a_fresh_retained_directory(self):
        path = Path(tempfile.mkdtemp(prefix="libra-required-checks-")) / "checks.json"
        path.write_text(json.dumps(all_green()), encoding="utf-8")
        done = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", str(path), "--expected-sha", SHA],
            capture_output=True, text=True, check=False,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(path.exists())

    def test_list_required_prints_the_seven_names(self):
        done = subprocess.run([sys.executable, "-I", str(SCRIPT), "--list-required"], capture_output=True, text=True, check=False)
        self.assertEqual(done.stdout.splitlines(), list(v.REQUIRED))


class WorkflowDrift(unittest.TestCase):
    """The required names must be exactly what the workflows produce, so a renamed job cannot
    silently turn a required check into a permanently missing one (or the reverse)."""

    def test_the_required_names_are_defined_by_ci_and_codeql_workflows(self):
        defined = v.workflow_names_in(ROOT / ".github" / "workflows")
        missing = [name for name in v.REQUIRED if name not in defined]
        self.assertEqual(missing, [], f"required check names no workflow defines: {missing}; defined: {sorted(defined)}")

    def test_the_parser_expands_inline_matrices_and_keeps_literals(self):
        text = (
            "name: X\njobs:\n  a:\n    name: literal job\n    runs-on: u\n"
            "  b:\n    name: build (${{ matrix.os }})\n    strategy:\n      matrix:\n        os: [one, two]\n"
        )
        self.assertEqual(v.workflow_job_names(text), {"literal job", "build (one)", "build (two)"})


if __name__ == "__main__":
    unittest.main()
