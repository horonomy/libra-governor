"""HORO-3141 LG04-T01: scripts/verify-release-checks.sh and the verify-tests job wiring.

The script is run for real with a fake `gh` on PATH that serves fixture pages. Nothing here
proves a hosted tag run (that stays NOT_VERIFIED until one exists); it proves the script's
decisions on the shapes GitHub returns, and that release.yml is wired as designed.
"""
import copy
import json
import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "verify-release-checks.sh"
EVALUATOR = ROOT / "tools" / "verify_required_checks.py"
RECEIPTS = ROOT / "tools" / "testdata" / "receipts"
RELEASE_YML = ROOT / ".github" / "workflows" / "release.yml"

SHA = "c6d26221897e7b56dcd033bbd8e5076f0b132adc"
REPO = "horonomy/libra-governor"
RUN_ID = 99001
OWN_SUITE = 777001
JOB_NAME = "verify required checks"

FAKE_GH = """#!/bin/sh
# Serves the slurped pages named by FAKE_CHECKS / FAKE_RUNS for `gh api --paginate --slurp <path>`.
for arg in "$@"; do last="$arg"; done
case "$last" in
  *check-runs*) cat "$FAKE_CHECKS" ;;
  *actions/runs*) cat "$FAKE_RUNS" ;;
  *) echo "fake gh: unexpected request $last" >&2; exit 9 ;;
esac
"""


def load(name: str):
    return json.loads((RECEIPTS / name).read_text(encoding="utf-8"))


def release_run_record():
    return {
        "id": RUN_ID,
        "path": ".github/workflows/release.yml",
        "head_sha": SHA,
        "event": "push",
        "head_branch": "v0.0.6",
        "head_repository": {"full_name": REPO},
        "check_suite_id": OWN_SUITE,
    }


def own_check_run():
    return {
        "id": 5551,
        "name": JOB_NAME,
        "status": "in_progress",
        "conclusion": None,
        "head_sha": SHA,
        "app": {"id": 15368, "slug": "github-actions"},
        "check_suite": {"id": OWN_SUITE},
    }


def pages(key: str, items: list, total: int, per_page: int) -> list:
    """GitHub-style pages: every page repeats total_count."""
    chunks = [items[i : i + per_page] for i in range(0, len(items), per_page)] or [[]]
    return [{"total_count": total, key: chunk} for chunk in chunks]


class ReleaseGate(unittest.TestCase):
    def run_gate(self, checks: list, runs: list, *, total_checks=None, total_runs=None, per_page=100, job_name=JOB_NAME):
        work = Path(tempfile.mkdtemp(prefix="libra-release-gate-"))
        bin_dir = work / "bin"
        bin_dir.mkdir()
        gh = bin_dir / "gh"
        gh.write_text(FAKE_GH, encoding="utf-8")
        gh.chmod(gh.stat().st_mode | stat.S_IXUSR)
        (work / "checks.json").write_text(
            json.dumps(pages("check_runs", checks, len(checks) if total_checks is None else total_checks, per_page)), encoding="utf-8"
        )
        (work / "runs.json").write_text(
            json.dumps(pages("workflow_runs", runs, len(runs) if total_runs is None else total_runs, per_page)), encoding="utf-8"
        )
        env = {
            **os.environ,
            "PATH": f"{bin_dir}:{os.environ['PATH']}",
            "FAKE_CHECKS": str(work / "checks.json"),
            "FAKE_RUNS": str(work / "runs.json"),
            "REPO": REPO,
            "SHA": SHA,
            "RUN_ID": str(RUN_ID),
            "JOB_NAME": job_name,
            "EVALUATOR": str(EVALUATOR),
            "WORKFLOWS_DIR": str(ROOT / ".github" / "workflows"),
        }
        return subprocess.run(["bash", str(SCRIPT)], env=env, capture_output=True, text=True, cwd=work, check=False)

    def green(self):
        checks, runs = load("main.checks.json")["check_runs"], load("main.workflow-runs.json")["workflow_runs"]
        return copy.deepcopy(checks) + [own_check_run()], copy.deepcopy(runs) + [release_run_record()]

    def test_all_seven_green_on_the_tagged_commit_passes(self):
        checks, runs = self.green()
        done = self.run_gate(checks, runs)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_pages_are_merged_before_the_decision(self):
        checks, runs = self.green()
        done = self.run_gate(checks, runs, per_page=3)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_a_commit_with_no_ci_record_fails_and_names_every_required_check(self):
        # Only the release run's own run and check run exist: the tag was pushed on a commit that never ran CI.
        done = self.run_gate([own_check_run()], [release_run_record()])
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        for name in load("main.checks.json")["check_runs"]:
            self.assertIn(name["name"], done.stdout + done.stderr)

    def test_a_check_still_running_fails_and_is_named(self):
        checks, runs = self.green()
        for c in checks:
            if c["name"] == "cargo clippy":
                c["status"], c["conclusion"] = "in_progress", None
        done = self.run_gate(checks, runs)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("cargo clippy", done.stdout + done.stderr)

    def test_a_failed_check_fails_and_is_named(self):
        checks, runs = self.green()
        for c in checks:
            if c["name"] == "cargo fmt":
                c["conclusion"] = "failure"
        done = self.run_gate(checks, runs)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("cargo fmt", done.stdout + done.stderr)

    def test_a_missing_check_fails_and_is_named(self):
        checks, runs = self.green()
        checks = [c for c in checks if c["name"] != "Analyze (rust)"]
        done = self.run_gate(checks, runs)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn("Analyze (rust)", done.stdout + done.stderr)

    def test_checks_that_ran_for_a_pull_request_not_a_push_to_main_do_not_count(self):
        checks, runs = self.green()
        for r in runs:
            if r["path"].endswith("ci.yml"):
                r["event"], r["head_branch"] = "pull_request", "some-branch"
        done = self.run_gate(checks, runs)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)

    def test_without_exactly_one_own_check_run_it_stops_before_judging(self):
        checks, runs = self.green()
        done = self.run_gate(checks, runs, job_name="some other job")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("cannot find exactly one own check run", done.stdout + done.stderr)

    def test_without_the_release_run_among_the_workflow_runs_it_stops(self):
        checks, runs = self.green()
        runs = [r for r in runs if r["id"] != RUN_ID]
        done = self.run_gate(checks, runs)
        self.assertNotEqual(done.returncode, 0)

    def test_a_truncated_check_list_is_rejected_not_judged(self):
        checks, runs = self.green()
        done = self.run_gate(checks, runs, total_checks=len(checks) + 5)
        self.assertEqual(done.returncode, 2, done.stdout + done.stderr)


class ReleaseWorkflowWiring(unittest.TestCase):
    text = RELEASE_YML.read_text(encoding="utf-8")

    def job_block(self, name: str) -> str:
        m = re.search(rf"^  {re.escape(name)}:\n(.*?)(?=^  [a-z][a-z-]*:\n|\Z)", self.text, re.M | re.S)
        self.assertIsNotNone(m, f"job {name} not found")
        return m.group(1)

    def test_create_release_needs_verify_tests(self):
        self.assertRegex(self.job_block("create-release"), r"needs: \[[^\]]*\bverify-tests\b[^\]]*\]")

    def test_verify_tests_is_read_only_and_not_run_for_pull_requests(self):
        block = self.job_block("verify-tests")
        self.assertIn("if: github.event_name != 'pull_request'", block)
        perms = re.search(r"permissions:\n((?:      [a-z-]+: [a-z]+\n)+)", block).group(1)
        self.assertEqual(sorted(line.strip() for line in perms.splitlines()), ["actions: read", "checks: read", "contents: read"])

    def test_the_judge_comes_from_the_default_branch_not_the_tag(self):
        block = self.job_block("verify-tests")
        self.assertIn("ref: ${{ github.event.repository.default_branch }}", block)
        self.assertIn("EVALUATOR: ${{ github.workspace }}/trusted/tools/verify_required_checks.py", block)
        self.assertIn("run: trusted/scripts/verify-release-checks.sh", block)

    def test_the_job_name_matches_what_the_script_looks_for(self):
        block = self.job_block("verify-tests")
        self.assertIn("name: verify required checks", block)
        self.assertIn("JOB_NAME: verify required checks", block)

    def test_no_workflow_expression_is_interpolated_into_a_shell_command(self):
        block = self.job_block("verify-tests")
        for line in block.splitlines():
            if line.strip().startswith("run:"):
                self.assertNotIn("${{", line)

    def test_the_script_never_deletes_or_signals(self):
        text = SCRIPT.read_text(encoding="utf-8")
        self.assertNotRegex(text, r"\brm\b|\bkill\b|pkill|killall")


if __name__ == "__main__":
    unittest.main()
