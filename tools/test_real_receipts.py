"""Real-receipt tests for tools/verify_required_checks.py (HORO-3141). Offline; nothing is deleted or signalled.

The fixtures under ``tools/testdata/receipts`` are trimmed copies of GitHub REST responses read on
2026-12-26 for horonomy/libra-governor:

- ``main``  - ``commits/{sha}/check-runs?filter=all`` and ``actions/runs?head_sha={sha}`` for main c6d26221
  (event ``push``): the seven required checks, all successful.
- ``pr403`` - the same two documents for PR #403 head e5da052d (event ``pull_request``): the macOS build
  was re-run once and BOTH runs sit in the SAME check suite and were cancelled for runner capacity.

Only the fields the evaluator reads are kept. The App identity (15368 / ``github-actions``) is the value
those receipts carry for the required checks; the evaluator itself still takes it as a required input.
Tests drive the CLI exactly as the future wiring would (``python -I``).
"""

import copy
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "tools" / "verify_required_checks.py"
RECEIPTS = ROOT / "tools" / "testdata" / "receipts"
WORKFLOWS = ROOT / ".github" / "workflows"
MAIN_SHA = "c6d26221897e7b56dcd033bbd8e5076f0b132adc"
PR403_SHA = "e5da052d32a1e90138c8802d066ed2544fed1586"
PR403_BRANCH = "v0.0.6/HORO-3096/fix/export_guarantee_wording"
MACOS = "cargo build & test (macos-latest)"
OLDER_MACOS_RUN, NEWER_MACOS_RUN = 160025667727, 160032353041


def load(name: str) -> dict:
    return json.loads((RECEIPTS / name).read_text(encoding="utf-8"))


def invoke(checks, workflow_runs, sha, event, branch, app_id="15368", slug="github-actions", repo="horonomy/libra-governor"):
    work = Path(tempfile.mkdtemp(prefix="libra-real-receipts-"))  # retained on purpose
    (work / "checks.json").write_text(json.dumps(checks), encoding="utf-8")
    (work / "workflow-runs.json").write_text(json.dumps(workflow_runs), encoding="utf-8")
    argv = [
        "--checks-json", str(work / "checks.json"), "--workflow-runs-json", str(work / "workflow-runs.json"),
        "--workflows-dir", str(WORKFLOWS), "--expected-sha", sha, "--expected-app-id", app_id,
        "--expected-app-slug", slug, "--expected-event", event, "--expected-branch", branch, "--expected-repo", repo,
    ]
    return subprocess.run([sys.executable, "-I", str(SCRIPT), *argv], capture_output=True, text=True, check=False)


def main_receipt(**kw):
    return invoke(load("main.checks.json"), load("main.workflow-runs.json"), MAIN_SHA, "push", "main", **kw)


def pr403_receipt(checks=None):
    return invoke(checks or load("pr403.checks.json"), load("pr403.workflow-runs.json"), PR403_SHA, "pull_request", PR403_BRANCH)


class RealReceipts(unittest.TestCase):
    def test_the_fixtures_have_the_observed_shape(self):
        runs = [r for r in load("pr403.checks.json")["check_runs"] if r["name"] == MACOS]
        self.assertEqual(sorted(r["id"] for r in runs), [OLDER_MACOS_RUN, NEWER_MACOS_RUN])
        self.assertEqual(len({r["check_suite"]["id"] for r in runs}), 1, "a GitHub re-run stays in the same check suite")
        self.assertTrue(any(r["name"] == "CodeQL" and r["app"]["slug"] != "github-actions" for r in load("pr403.checks.json")["check_runs"]))

    def test_main_at_c6d26221_passes_all_seven(self):
        done = main_receipt()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(done.stdout.count("PASS "), 7)

    def test_pr403_fails_only_on_the_cancelled_macos_job(self):
        done = pr403_receipt()
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(f"FAIL {MACOS}: conclusion=cancelled", done.stdout)
        self.assertEqual(done.stdout.count("PASS "), 6)
        self.assertNotIn("Traceback", done.stderr)

    def test_the_newest_rerun_in_the_suite_decides_not_the_oldest(self):
        recovered = load("pr403.checks.json")
        for run in recovered["check_runs"]:
            if run["id"] == NEWER_MACOS_RUN:
                run["conclusion"] = "success"
        done = pr403_receipt(recovered)
        self.assertEqual(done.returncode, 0, "newest re-run succeeded, older cancelled run must not mask it: " + done.stdout)

    def test_an_older_success_does_not_hide_a_newer_cancelled_rerun(self):
        masked = load("pr403.checks.json")
        for run in masked["check_runs"]:
            if run["id"] == OLDER_MACOS_RUN:
                run["conclusion"] = "success"
        done = pr403_receipt(masked)
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertIn(f"FAIL {MACOS}", done.stdout)

    def test_the_wrong_expectations_never_pass_main(self):
        cases = (
            ("branch", main_receipt_with_branch("release/x")),
            ("event", invoke(load("main.checks.json"), load("main.workflow-runs.json"), MAIN_SHA, "pull_request", "main")),
            ("app slug", main_receipt(slug="some-other-app")),
            ("app id", main_receipt(app_id="1")),
            ("repository", main_receipt(repo="someone-else/libra-governor")),
        )
        for label, done in cases:
            with self.subTest(label):
                self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
                self.assertNotIn("PASS cargo fmt", done.stdout)

    def test_a_different_commit_never_passes_with_these_receipts(self):
        done = invoke(load("main.checks.json"), load("main.workflow-runs.json"), PR403_SHA, "push", "main")
        self.assertEqual(done.returncode, 1, done.stdout)

    def test_the_fixtures_were_not_modified_by_the_runs(self):
        before = copy.deepcopy(load("main.checks.json"))
        main_receipt()
        self.assertEqual(before, load("main.checks.json"))


def main_receipt_with_branch(branch):
    return invoke(load("main.checks.json"), load("main.workflow-runs.json"), MAIN_SHA, "push", branch)


if __name__ == "__main__":
    unittest.main()
