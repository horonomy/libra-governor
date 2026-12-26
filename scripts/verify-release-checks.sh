#!/usr/bin/env bash
# Release gate (HORO-3141 LG04-T01): succeed only if every required check of the tagged commit
# succeeded, judged by tools/verify_required_checks.py.
#
# Run by the `verify-tests` job of .github/workflows/release.yml from a checkout of the DEFAULT
# BRANCH (trusted code), never from the tag under test. It fetches, with the job's own read-only
# token, the check runs and workflow runs of $SHA, takes the GitHub App identity from this job's
# own check run (nothing is hard-coded), and passes both to the evaluator.
#
# Inputs, all from the environment (never interpolated into this script by the workflow):
#   REPO          owner/name
#   SHA           the tagged commit (github.sha)
#   RUN_ID        github.run_id of this release run
#   JOB_NAME      the display name of the verify-tests job
#   EVALUATOR     path to tools/verify_required_checks.py (trusted copy)
#   WORKFLOWS_DIR .github/workflows of the checkout of $SHA (the evaluator's drift check)
set -euo pipefail

: "${REPO:?}" "${SHA:?}" "${RUN_ID:?}" "${JOB_NAME:?}" "${EVALUATOR:?}" "${WORKFLOWS_DIR:?}"
work="$(mktemp -d)"

# --slurp turns the pages into one array; the evaluator needs one object whose total_count it
# can compare with the number of runs, so a truncated page is detected there.
gh api --paginate --slurp "repos/${REPO}/commits/${SHA}/check-runs?per_page=100" |
  jq '{total_count: .[0].total_count, check_runs: [.[].check_runs[]]}' > "${work}/checks.json"
gh api --paginate --slurp "repos/${REPO}/actions/runs?head_sha=${SHA}&per_page=100" |
  jq '{total_count: .[0].total_count, workflow_runs: [.[].workflow_runs[]]}' > "${work}/runs.json"

# This job's own check run names the App that produces check runs in this repository.
suite="$(jq -r --argjson id "${RUN_ID}" \
  '[.workflow_runs[] | select(.id == $id) | .check_suite_id] | if length == 1 then .[0] else empty end' \
  "${work}/runs.json")"
[ -n "${suite}" ] || { echo "::error::cannot find this release run (${RUN_ID}) among the workflow runs of ${SHA}"; exit 2; }
app="$(jq -c --argjson suite "${suite}" --arg name "${JOB_NAME}" \
  '[.check_runs[] | select(.check_suite.id == $suite and .name == $name) | .app]
   | if length == 1 then {id: .[0].id, slug: .[0].slug} else empty end' "${work}/checks.json")"
[ -n "${app}" ] || { echo "::error::cannot find exactly one own check run named '${JOB_NAME}'"; exit 2; }

python3 -I "${EVALUATOR}" \
  --checks-json "${work}/checks.json" \
  --workflow-runs-json "${work}/runs.json" \
  --workflows-dir "${WORKFLOWS_DIR}" \
  --expected-sha "${SHA}" \
  --expected-app-id "$(jq -r .id <<< "${app}")" \
  --expected-app-slug "$(jq -r .slug <<< "${app}")" \
  --expected-event push \
  --expected-branch main \
  --expected-repo "${REPO}"
