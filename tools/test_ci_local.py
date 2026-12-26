"""Tests for scripts/ci-local.sh (HORO-3141 LG04-T05). Offline; stand-in steps; no deletion.

The script is driven with a small steps file of stand-in commands, so no cargo build
or install runs. Fixtures live in fresh directories that are kept afterwards.
"""

import re
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "ci-local.sh"
HELPER = ROOT / "scripts" / "ci-local-first-install.sh"
WORKFLOWS = ROOT / ".github" / "workflows"

OK_TESTS = "sh -c 'echo \"test result: ok. 4 passed; 0 failed; 0 ignored\"'"


def fresh_dir() -> Path:
    return Path(tempfile.mkdtemp(prefix="libra-ci-local-test-"))


def run_script(steps: str | None, *extra: str, result: Path | None = None):
    work = fresh_dir()
    args = ["sh", str(SCRIPT)]
    if steps is not None:
        steps_file = work / "steps.txt"
        steps_file.write_text(steps, encoding="utf-8")
        args += ["--steps-file", str(steps_file)]
    result = result if result is not None else work / "result.txt"
    args += ["--result", str(result), *extra]
    done = subprocess.run(args, cwd=ROOT, capture_output=True, text=True, check=False)
    return done, result


class Statuses(unittest.TestCase):
    def test_all_steps_pass_gives_exit_zero_and_a_complete_result_file(self):
        done, result = run_script(f"one|T|{OK_TESTS}\ntwo|-|true\n")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        text = result.read_text(encoding="utf-8")
        self.assertIn("PASS one exit=0 tests_passed=4 tests_failed=0", text)
        self.assertIn("PASS two exit=0", text)
        self.assertIn("summary PASS=2 FAIL=0 NOT_RUN=0 tests_passed=4 tests_failed=0", text)

    def test_result_file_records_commit_tool_versions_and_test_counts(self):
        _, result = run_script(f"one|T|{OK_TESTS}\n")
        text = result.read_text(encoding="utf-8")
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, check=True)
        self.assertIn(f"commit={head.stdout.strip()}", text)
        for key in ("cargo=", "rustc=", "python3=", "dirty_files=", "started=", "finished="):
            self.assertIn(key, text)
        self.assertRegex(text, r"tests_passed=4 tests_failed=0\n")

    def test_a_failing_step_is_FAIL_and_the_exit_status_is_non_zero(self):
        done, result = run_script("good|-|true\nbad|-|sh -c 'exit 3'\nafter|-|true\n")
        self.assertEqual(done.returncode, 1)
        text = result.read_text(encoding="utf-8")
        self.assertIn("FAIL bad exit=3", text)
        self.assertIn("PASS after exit=0", text, "later steps still run after a failure")
        self.assertIn("summary PASS=2 FAIL=1 NOT_RUN=0", text)

    def test_a_step_whose_tool_is_missing_is_NOT_RUN_and_the_exit_status_is_non_zero(self):
        done, result = run_script("good|-|true\nghost|-|libra-no-such-tool-xyz --flag\n")
        self.assertEqual(done.returncode, 1)
        text = result.read_text(encoding="utf-8")
        self.assertIn("NOT_RUN ghost reason=tool-missing:libra-no-such-tool-xyz", text)
        self.assertIn("summary PASS=1 FAIL=0 NOT_RUN=1", text)

    def test_every_recorded_step_status_is_exactly_pass_fail_or_not_run(self):
        _, result = run_script("a|-|true\nb|-|sh -c 'exit 1'\nc|-|libra-no-such-tool-xyz\n")
        statuses = {line.split()[0] for line in result.read_text(encoding="utf-8").splitlines() if re.match(r"^(PASS|FAIL|NOT_RUN) ", line)}
        self.assertEqual(statuses, {"PASS", "FAIL", "NOT_RUN"})

    def test_a_test_step_that_passes_zero_tests_fails(self):
        done, result = run_script("silent|T|true\n")
        self.assertEqual(done.returncode, 1)
        self.assertIn("FAIL silent exit=0 reason=zero-tests-passed", result.read_text(encoding="utf-8"))

    def test_test_counts_are_summed_across_result_lines_and_steps(self):
        steps = (
            "a|T|sh -c 'echo \"test result: ok. 3 passed; 0 failed; 0 ignored\"; echo \"test result: ok. 5 passed; 0 failed\"'\n"
            "b|T|sh -c 'echo \"test result: FAILED. 1 passed; 2 failed\"; exit 101'\n"
        )
        done, result = run_script(steps)
        self.assertEqual(done.returncode, 1)
        text = result.read_text(encoding="utf-8")
        self.assertIn("PASS a exit=0 tests_passed=8 tests_failed=0", text)
        self.assertIn("FAIL b exit=101 tests_passed=1 tests_failed=2", text)
        self.assertIn("tests_passed=9 tests_failed=2", text)

    def test_an_existing_result_file_is_never_overwritten(self):
        existing = fresh_dir() / "result.txt"
        existing.write_text("evidence from an earlier run\n", encoding="utf-8")
        done, _ = run_script("a|-|true\n", result=existing)
        self.assertEqual(done.returncode, 2)
        self.assertEqual(existing.read_text(encoding="utf-8"), "evidence from an earlier run\n")

    def test_step_logs_are_kept_next_to_the_result(self):
        _, result = run_script("a|-|sh -c 'echo marker-output'\n")
        log = Path(f"{result}.log.a")
        self.assertTrue(log.exists())
        self.assertIn("marker-output", log.read_text(encoding="utf-8"))

    def test_leftover_step_logs_are_never_overwritten(self):
        work = fresh_dir()
        result = work / "result.txt"
        leftover = Path(f"{result}.log.a")
        leftover.write_text("log from an earlier run\n", encoding="utf-8")
        done, _ = run_script("a|-|sh -c 'echo new'\n", result=result)
        self.assertEqual(done.returncode, 2)
        self.assertEqual(leftover.read_text(encoding="utf-8"), "log from an earlier run\n")
        self.assertFalse(result.exists())

    def test_a_last_steps_line_without_a_trailing_newline_still_runs(self):
        done, result = run_script("a|-|true\nlast|-|sh -c 'exit 5'")
        self.assertEqual(done.returncode, 1)
        self.assertIn("FAIL last exit=5", result.read_text(encoding="utf-8"))

    def test_only_runs_just_the_named_steps_and_leaves_the_others_out(self):
        proc, result = run_script("a|-|true\nb|-|false\nc|-|true\n", "--only", "a,c")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        text = result.read_text()
        self.assertIn("PASS a", text)
        self.assertIn("PASS c", text)
        self.assertNotIn(" b ", text)

    def test_only_with_an_unknown_or_empty_list_is_a_usage_error(self):
        for bad in ("zz", "", ",", " "):
            proc, _ = run_script("a|-|true\n", "--only", bad)
            self.assertEqual(proc.returncode, 2, (bad, proc.stderr))

    def test_on_github_actions_the_step_output_goes_into_the_job_log(self):
        import os
        env = {**os.environ, "GITHUB_ACTIONS": "true"}
        work = fresh_dir()
        (work / "steps.txt").write_text("a|-|echo ok-marker\n", encoding="utf-8")
        done = subprocess.run(["sh", str(SCRIPT), "--steps-file", str(work / "steps.txt"), "--result", str(work / "r.txt")],
                              cwd=ROOT, capture_output=True, text=True, env=env, check=False)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("::group::ci-local step a", done.stdout)
        self.assertIn("ok-marker", done.stdout)

    def test_a_failed_step_prints_its_log_tail_so_a_ci_log_shows_why(self):
        proc, _ = run_script("a|-|sh -c 'echo boom-marker; exit 3'\n")
        self.assertEqual(proc.returncode, 1)
        self.assertIn("boom-marker", proc.stderr)

    def test_bad_usage_exits_two(self):
        done = subprocess.run(["sh", str(SCRIPT), "--bogus"], cwd=ROOT, capture_output=True, text=True, check=False)
        self.assertEqual(done.returncode, 2)


class WiringDrift(unittest.TestCase):
    """ci.yml runs its checks through scripts/ci-local.sh, so the script is the single list.
    These tests fail if ci.yml names a step the script lacks, drops a required step, or
    runs a covered cargo command inline again."""

    @staticmethod
    def listed() -> dict[str, str]:
        out = subprocess.run(["sh", str(SCRIPT), "--list"], cwd=ROOT, capture_output=True, text=True, check=True).stdout
        steps = {}
        for line in out.splitlines():
            step_id, _flags, command = line.split("\t", 2)
            steps[step_id] = command
        return steps

    @staticmethod
    def single_line_runs(workflow: str) -> list[str]:
        text = (WORKFLOWS / workflow).read_text(encoding="utf-8")
        return [m.group(1).strip() for m in re.finditer(r"^\s+(?:- name: .*\n\s+)?(?:- )?run: (cargo [^\n|>]+)$", text, re.M)]

    @staticmethod
    def ci_only_ids() -> list[str]:
        text = (WORKFLOWS / "ci.yml").read_text(encoding="utf-8")
        return [i for group in re.findall(r"^\s+(?:- )?(?:run: )?scripts/ci-local\.sh --only ([a-z_,]+) --result ", text, re.M) for i in group.split(",")]

    def test_the_required_steps_exist_in_the_documented_order(self):
        ids = list(self.listed())
        self.assertEqual(
            ids,
            ["fmt", "clippy", "build", "test", "doctest", "preserve_order", "trusted_clippy", "trusted_test",
             "first_install", "site", "release_status", "public_product",
             "web_install", "web_typecheck", "web_test", "web_openapi", "local_ui_assets"],
        )

    def test_the_acceptance_named_items_are_present(self):
        steps = self.listed()
        self.assertIn("cargo test --workspace --doc", steps["doctest"])
        self.assertIn("--features trusted-principal", steps["trusted_test"])
        self.assertIn("ci-local-first-install.sh", steps["first_install"])
        self.assertTrue(HELPER.exists())

    def test_every_step_ci_yml_calls_exists_in_the_script(self):
        known = set(self.listed())
        called = self.ci_only_ids()
        self.assertGreaterEqual(len(called), 8, called)
        self.assertEqual([i for i in called if i not in known], [], "ci.yml calls a step the script does not have")

    def test_ci_yml_calls_every_step_it_used_to_run_inline(self):
        self.assertEqual(
            sorted(set(self.ci_only_ids())),
            sorted(["fmt", "clippy", "build", "test", "preserve_order", "first_install", "site", "release_status", "public_product"]
                   + ["web_install", "web_typecheck", "web_test", "web_openapi", "local_ui_assets"]),
        )

    def test_ci_yml_has_no_inline_cargo_command_left(self):
        self.assertEqual(self.single_line_runs("ci.yml"), [], "a cargo command is back in ci.yml; add it to scripts/ci-local.sh and call it")

    def test_the_trusted_principal_job_commands_are_in_the_script(self):
        commands = set(self.listed().values())
        expected = [c for c in self.single_line_runs("two-principal-harness.yml") if "trusted-principal" in c]
        self.assertGreaterEqual(len(expected), 2, expected)
        self.assertEqual([c for c in expected if c not in commands], [])

    def test_the_script_runs_the_non_cargo_ci_steps_too(self):
        text = SCRIPT.read_text(encoding="utf-8") + HELPER.read_text(encoding="utf-8")
        for token in ("scripts/install.sh", "tools/build_site.py", "tools/check_release_status.py",
                      "tools/check_public_product.py", "tools.test_release_status", "tools.test_check_public_product",
                      "hook user-prompt-submit", "doctor --json", "mdbook --version 0.5.2"):
            self.assertIn(token, text, f"scripts/ci-local.sh no longer covers {token!r}")

    def test_the_first_install_helper_never_deletes_anything_and_isolates_home(self):
        text = HELPER.read_text(encoding="utf-8")
        self.assertNotRegex(text, r"\brm\b")
        for token in ('HOME="$root/home"', 'CARGO_HOME="$root/cargo"', "LIBRA_GOVERNOR_STATE_DIR", "LIBRA_GOVERNOR_CLAUDE_DIR"):
            self.assertIn(token, text)

    def test_the_first_install_helper_strips_a_trailing_slash_from_tmpdir(self):
        # macOS TMPDIR ends in "/"; a "//" root is refused by the installer as a non-normalised locator.
        self.assertIn('${tmp_base%/}/libra-ci-local-first-install', HELPER.read_text(encoding="utf-8"))

    def test_the_script_itself_never_deletes_or_signals(self):
        text = SCRIPT.read_text(encoding="utf-8")
        self.assertNotRegex(text, r"\brm\b|\bkill\b|pkill|killall|\btruncate\b")


if __name__ == "__main__":
    unittest.main()
