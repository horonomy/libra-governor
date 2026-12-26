#!/bin/sh
# The "fresh install and first preflight" step of ci.yml, run in a fresh,
# isolated HOME so it cannot touch a developer's real install, settings or state.
# Used by scripts/ci-local.sh (HORO-3141 LG04-T05). The isolated directory is kept
# afterwards (nothing is deleted); its path is printed.
set -eu

real_home="$HOME"
RUSTUP_HOME="${RUSTUP_HOME:-$real_home/.rustup}"
export RUSTUP_HOME
# macOS TMPDIR ends in "/": joining it unchanged gives a "//" path, which the installer
# refuses as a non-normalised configuration locator.
tmp_base="${TMPDIR:-/tmp}"
root=$(mktemp -d "${tmp_base%/}/libra-ci-local-first-install.XXXXXX")
export HOME="$root/home"
export CARGO_HOME="$root/cargo"
export LIBRA_GOVERNOR_CLAUDE_DIR="$root/claude"
export LIBRA_GOVERNOR_STATE_DIR="$root/state"
mkdir -p "$HOME" "$CARGO_HOME" "$LIBRA_GOVERNOR_CLAUDE_DIR"
export PATH="$CARGO_HOME/bin:$PATH"
echo "first-install isolated root (kept): $root"

cleanup() {
  libra-governor daemon stop || true
}
trap cleanup EXIT

./scripts/install.sh
libra-governor doctor --json
preflight_output="$(printf '%s\n' '{"session_id":"ci-fresh-install","cwd":".","prompt":"fresh install preflight","hook_event_name":"UserPromptSubmit"}' | libra-governor hook user-prompt-submit)"
printf '%s\n' "$preflight_output"
PREFLIGHT_OUTPUT="$preflight_output" python3 - <<'PY'
import json, os
value = json.loads(os.environ["PREFLIGHT_OUTPUT"])
context = value["hookSpecificOutput"]["additionalContext"]
if "Preflight complete" not in context:
    raise SystemExit(f"fresh install preflight was unavailable: {context!r}")
PY
