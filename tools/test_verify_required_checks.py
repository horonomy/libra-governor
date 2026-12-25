"""Tests for tools/verify_required_checks.py (HORO-3141 LG04-T01, offline, no deletion)."""

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from tools import verify_required_checks as v

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tools" / "verify_required_checks.py"


def run(name: str, conclusion: str | None = "success", status: str = "completed", **extra) -> dict:
    record = {"name": name, "status": status, "conclusion": conclusion, "id": 1}
    record.update(extra)
    return record


def all_green() -> list[dict]:
    return [run(name, id=i + 1) for i, name in enumerate(v.REQUIRED)]


class Decision(unittest.TestCase):
    def test_seven_required_checks_all_succeeding_passes(self):
        ok, report = v.evaluate(all_green())
        self.assertTrue(ok, report)
        self.assertEqual(len(v.REQUIRED), 7)
        self.assertEqual(report, [f"PASS {name}" for name in v.REQUIRED])

    def test_accepts_the_api_object_shape(self):
        ok, _ = v.evaluate({"total_count": 7, "check_runs": all_green()})
        self.assertTrue(ok)

    def test_a_missing_required_check_fails_and_names_it(self):
        runs = [r for r in all_green() if r["name"] != "Analyze (rust)"]
        ok, report = v.evaluate(runs)
        self.assertFalse(ok)
        self.assertIn("FAIL Analyze (rust): missing (no check run recorded for this commit)", report)
        self.assertEqual(sum(line.startswith("FAIL") for line in report), 1)

    def test_a_check_still_running_fails_and_names_it(self):
        runs = all_green()
        runs[3] = run("cargo build & test (macos-latest)", conclusion=None, status="in_progress", id=4)
        ok, report = v.evaluate(runs)
        self.assertFalse(ok)
        self.assertIn("FAIL cargo build & test (macos-latest): not finished (status=in_progress)", report)

    def test_every_non_success_conclusion_fails(self):
        for conclusion in ("failure", "cancelled", "skipped", "neutral", "timed_out", "action_required", None):
            with self.subTest(conclusion=conclusion):
                runs = all_green()
                runs[0] = run("cargo fmt", conclusion=conclusion, id=1)
                ok, report = v.evaluate(runs)
                self.assertFalse(ok)
                self.assertIn(f"FAIL cargo fmt: conclusion={conclusion}", report)

    def test_a_commit_with_no_ci_record_fails_every_required_check(self):
        for empty in ([], {"total_count": 0, "check_runs": []}):
            ok, report = v.evaluate(empty)
            self.assertFalse(ok)
            self.assertEqual(len(report), 7)
            self.assertTrue(all(line.startswith("FAIL") and "missing" in line for line in report))

    def test_checks_that_are_not_required_are_ignored(self):
        runs = all_green() + [
            run("two-principal harness (disposable container)", conclusion="failure", id=90),
            run("SonarCloud Code Analysis", conclusion="failure", id=91),
        ]
        ok, report = v.evaluate(runs)
        self.assertTrue(ok, report)

    def test_the_latest_run_of_a_rerun_check_decides(self):
        older_failure_newer_success = all_green()
        older_failure_newer_success[0] = run("cargo fmt", "failure", completed_at="2026-12-25T09:00:00Z", id=10)
        older_failure_newer_success.append(run("cargo fmt", "success", completed_at="2026-12-25T10:00:00Z", id=11))
        self.assertTrue(v.evaluate(older_failure_newer_success)[0])

        older_success_newer_failure = all_green()
        older_success_newer_failure[0] = run("cargo fmt", "success", completed_at="2026-12-25T09:00:00Z", id=10)
        older_success_newer_failure.append(run("cargo fmt", "failure", completed_at="2026-12-25T10:00:00Z", id=11))
        self.assertFalse(v.evaluate(older_success_newer_failure)[0])

        success_then_unfinished_rerun = all_green()
        success_then_unfinished_rerun[0] = run("cargo fmt", "success", completed_at="2026-12-25T09:00:00Z", id=10)
        success_then_unfinished_rerun.append(
            run("cargo fmt", None, status="in_progress", started_at="2026-12-25T10:00:00Z", id=11)
        )
        self.assertFalse(v.evaluate(success_then_unfinished_rerun)[0])

    def test_malformed_input_is_an_input_error_not_a_pass(self):
        for bad in ("not a list", 3, {"check_runs": "x"}, [1, 2], None):
            with self.subTest(bad=bad), self.assertRaises(v.InputError):
                v.evaluate(bad)


class Cli(unittest.TestCase):
    """Fixtures are written to fresh retained directories; nothing is deleted."""

    def invoke(self, document, *args) -> subprocess.CompletedProcess:
        path = Path(tempfile.mkdtemp(prefix="libra-required-checks-")) / "checks.json"
        path.write_text(json.dumps(document), encoding="utf-8")
        return subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", str(path), *args],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_exit_status_zero_when_all_required_checks_succeed(self):
        result = self.invoke(all_green())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count("PASS "), 7)

    def test_exit_status_one_and_names_listed_when_a_check_is_missing(self):
        runs = [r for r in all_green() if r["name"] != "cargo clippy"]
        result = self.invoke(runs)
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL cargo clippy: missing", result.stdout)

    def test_exit_status_two_on_unreadable_or_malformed_input(self):
        self.assertEqual(self.invoke("oops").returncode, 2)
        missing = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--checks-json", "/nonexistent/checks.json"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(missing.returncode, 2)
        self.assertEqual(
            subprocess.run([sys.executable, "-I", str(SCRIPT)], capture_output=True, text=True, check=False).returncode, 2
        )

    def test_list_required_prints_the_seven_names(self):
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), "--list-required"], capture_output=True, text=True, check=False
        )
        self.assertEqual(result.stdout.splitlines(), list(v.REQUIRED))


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
