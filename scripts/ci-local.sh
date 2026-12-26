#!/bin/sh
# Run the checks CI runs for one commit, in order, and write one result file.
#
# HORO-3141 LG04-T05. This is the single place that lists what "CI" means for
# the Governor build-and-test job. `.github/workflows/ci.yml` runs its checks by
# calling `scripts/ci-local.sh --only <step>`, so CI and a local run execute the
# same commands; `tools/test_ci_local.py` fails if ci.yml names a step the script
# does not have or runs a cargo command inline again.
#
# Usage:
#   scripts/ci-local.sh [--result FILE] [--steps-file FILE] [--only ID[,ID...]]
#   scripts/ci-local.sh --list           # id<TAB>flags<TAB>command, one step per line
#
# Each step ends as exactly one of PASS, FAIL or NOT_RUN. NOT_RUN means the step
# was not executed (its tool is missing or it was not selected); FAIL and NOT_RUN
# both make the exit status non-zero, so a run that skipped a step can never
# look green. The result file records the commit, tool versions and the number
# of tests that passed and failed. It is never overwritten and nothing is
# deleted: per-step logs are kept next to it. A failed step also prints the tail of
# its log, so a CI log shows why. `--only` runs just the named steps (the others are
# left out, not NOT_RUN); an unknown id or an empty selection is a usage error.
#
# Run it from a clean checkout and give the build its own target directory, e.g.
#   CARGO_TARGET_DIR=<fresh dir> scripts/ci-local.sh --result <fresh dir>/result.txt
#
# Exit status: 0 every step PASS; 1 any FAIL or NOT_RUN; 2 usage error.
#
# Steps file lines (for tests): `id|flags|command` where flags is `-` or `T`
# (`T` = counts tests; zero passed tests then fails the step).
set -u

builtin_steps() {
  cat <<'STEPS'
fmt|-|cargo fmt --all -- --check
clippy|-|cargo clippy --workspace --all-targets -- -D warnings
build|-|cargo build --workspace --all-targets
test|T|cargo test --workspace
doctest|-|cargo test --workspace --doc
preserve_order|T|cargo test -p libra-governor-domain --features serde_json/preserve_order durable_position_keeps_the_same_encoding_across_json_map_features
trusted_clippy|-|cargo clippy -p libra-governor-cli -p libra-governor-daemon --features trusted-principal --all-targets -- -D warnings
trusted_test|T|cargo test -p libra-governor-cli -p libra-governor-daemon --features trusted-principal
first_install|-|sh scripts/ci-local-first-install.sh
site|-|sh -c 'cargo install mdbook --version 0.5.2 --locked && python3 tools/build_site.py'
release_status|-|sh -c 'git fetch --tags --force --quiet origin && python3 -m unittest tools.test_release_status && python3 tools/check_release_status.py'
public_product|-|sh -c 'python3 -m unittest tools.test_check_public_product && python3 tools/check_public_product.py'
web_install|-|pnpm --dir web install --frozen-lockfile
web_typecheck|-|pnpm --dir web run typecheck
web_test|-|pnpm --dir web run test
web_openapi|-|pnpm --dir web run openapi:check
local_ui_assets|-|python3 scripts/local-ui-assets.py check
STEPS
}

result=""
steps_file=""
only=""
only_set=""
mode=run
while [ $# -gt 0 ]; do
  case "$1" in
    --list) mode=list ;;
    --result) shift; result="${1:-}" ;;
    --steps-file) shift; steps_file="${1:-}" ;;
    --only) shift; only="${1:-}"; only_set=1 ;;
    *) echo "ci-local: unknown argument: $1" >&2; exit 2 ;;
  esac
  shift || true
done

if [ -n "$steps_file" ]; then
  [ -r "$steps_file" ] || { echo "ci-local: cannot read steps file: $steps_file" >&2; exit 2; }
  steps_cmd() { cat "$steps_file"; }
else
  steps_cmd() { builtin_steps; }
fi

if [ "$mode" = list ]; then
  steps_cmd | awk -F'|' '{ printf "%s\t%s\t", $1, $2; sub(/^[^|]*\|[^|]*\|/, ""); print }'
  exit 0
fi

if [ -n "$only_set" ] && [ -z "$only" ]; then
  echo "ci-local: --only needs a non-empty step list" >&2
  exit 2
fi
if [ -n "$only" ]; then
  selected=0
  known=$(steps_cmd | awk -F'|' '{print $1}')
  for want in $(printf '%s' "$only" | tr ',' ' '); do
    printf '%s\n' "$known" | grep -qx "$want" || { echo "ci-local: --only names an unknown step: $want" >&2; exit 2; }
    selected=$((selected + 1))
  done
  [ "$selected" -gt 0 ] || { echo "ci-local: --only selected no step" >&2; exit 2; }
fi

sha=$(git rev-parse HEAD 2>/dev/null || echo "unknown")
[ -n "$result" ] || result="$PWD/ci-local-result-$(printf '%s' "$sha" | cut -c1-12).txt"
if [ -e "$result" ]; then
  echo "ci-local: refusing to overwrite an existing result file: $result" >&2
  exit 2
fi
log_prefix="$result.log"
for existing in "$log_prefix".*; do
  if [ -e "$existing" ]; then
    echo "ci-local: refusing to reuse existing step logs next to the result: $existing" >&2
    exit 2
  fi
done
dirty=$(git status --porcelain 2>/dev/null | wc -l | tr -d ' ')

version_of() { "$@" --version 2>/dev/null | head -n 1 || true; }
{
  echo "commit=$sha"
  echo "dirty_files=$dirty"
  echo "started=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "cargo=$(version_of cargo)"
  echo "rustc=$(version_of rustc)"
  echo "python3=$(version_of python3)"
  echo "---"
} > "$result"

pass=0; fail=0; not_run=0; tests_passed=0; tests_failed=0
lines=$(mktemp "$result.steps.XXXXXX")
steps_cmd > "$lines"
while IFS='|' read -r id flags cmd || [ -n "$id" ]; do
  [ -n "$id" ] || continue
  if [ -n "$only" ]; then
    case ",$only," in *",$id,"*) ;; *) continue ;; esac
  fi
  tool=$(printf '%s' "$cmd" | awk '{print $1}')
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "NOT_RUN $id reason=tool-missing:$tool" >> "$result"
    not_run=$((not_run + 1))
    continue
  fi
  log="$log_prefix.$id"
  sh -c "$cmd" > "$log" 2>&1 < /dev/null
  code=$?
  if [ -n "${GITHUB_ACTIONS:-}" ]; then
    # Hosted CI: put the step's whole output in the job log (a collapsed group), pass or fail.
    echo "::group::ci-local step $id (exit $code)"
    cat "$log"
    echo "::endgroup::"
  fi
  p=$(sed -n 's/^test result: [a-zA-Z]*\. \([0-9][0-9]*\) passed; \([0-9][0-9]*\) failed.*/\1 \2/p' "$log" | awk '{a+=$1; b+=$2} END {print a+0, b+0}')
  step_passed=${p% *}; step_failed=${p#* }
  tests_passed=$((tests_passed + step_passed)); tests_failed=$((tests_failed + step_failed))
  if [ "$code" -ne 0 ]; then
    echo "FAIL $id exit=$code tests_passed=$step_passed tests_failed=$step_failed" >> "$result"
    fail=$((fail + 1))
    echo "ci-local: step $id failed (exit $code); last 200 lines of $log:" >&2
    tail -n 200 "$log" >&2
  elif [ "$flags" = T ] && [ "$step_passed" -eq 0 ]; then
    echo "FAIL $id exit=0 reason=zero-tests-passed" >> "$result"
    fail=$((fail + 1))
    echo "ci-local: step $id passed zero tests; last 200 lines of $log:" >&2
    tail -n 200 "$log" >&2
  else
    echo "PASS $id exit=0 tests_passed=$step_passed tests_failed=$step_failed" >> "$result"
    pass=$((pass + 1))
  fi
done < "$lines"

{
  echo "---"
  echo "summary PASS=$pass FAIL=$fail NOT_RUN=$not_run tests_passed=$tests_passed tests_failed=$tests_failed"
  echo "finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
} >> "$result"
cat "$result"
[ "$fail" -eq 0 ] && [ "$not_run" -eq 0 ]
