#!/bin/sh
# Offline regression controls for the artifact the recipe reports (HORO-2824).
#
# `cargo`, `shasum`, `uname` and `otool` are stubs on PATH, the script under test is copied
# into a throwaway tree, and no real toolchain, build or binary is involved. The stub models
# cargo's documented `--message-format=json-render-diagnostics` output (compiler-artifact
# with `executable` and `fresh`, build-finished with `success`), where a triple selected by
# a config file (build.target) puts the binary under <target-dir>/<triple>/release. A pass
# shows how the script reacts to that modelled output; it is NOT evidence about any real
# binary, and the stub's JSON is only as faithful as the cargo reference documentation.
#
# Usage: tests/repro-build/artifact-path.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "artifact-path: no script at $under_test" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-artifact-path.XXXXXX") || exit 2
fail=0
pass=0

mkdir -p "$work/bin" "$work/repo/scripts" "$work/home"
cp "$under_test" "$work/repo/scripts/repro-build.sh"
chmod +x "$work/repo/scripts/repro-build.sh"
manifest="$work/repo/crates/cli/Cargo.toml"

# STUB_MODE selects the modelled outcome; STUB_CONFIG_TARGET models build.target from a config file.
cat > "$work/bin/cargo" <<'S'
#!/bin/sh
echo "cargo-invoked $*" >> "$STUB_LOG"
json=0
for a in "$@"; do [ "$a" = "--message-format=json-render-diagnostics" ] && json=1; done
out="$CARGO_TARGET_DIR/${STUB_CONFIG_TARGET:+$STUB_CONFIG_TARGET/}release"
exe="$out/libra-governor"
mode="${STUB_MODE:-ok}"
fresh=false
[ "$mode" = cached ] && fresh=true
if [ "$mode" != cached ] && [ "$mode" != exit_nonzero ] && [ "$mode" != nobuild ]; then
  mkdir -p "$out"; echo fresh > "$exe"
fi
if [ "$mode" = cached ]; then mkdir -p "$out"; [ -f "$exe" ] || echo cached > "$exe"; fi
echo "warning: stub diagnostic line" >&2
if [ "$json" = 1 ]; then
  m="$STUB_MANIFEST"
  echo '{"reason":"compiler-message","package_id":"x","message":{"rendered":"warning: stub"}}'
  echo "{\"reason\":\"compiler-artifact\",\"package_id\":\"path+file:///x/crates/core#libra-governor-core@0.0.6\",\"manifest_path\":\"/x/crates/core/Cargo.toml\",\"target\":{\"kind\":[\"lib\"],\"crate_types\":[\"lib\"],\"name\":\"libra_governor_core\"},\"filenames\":[\"/x/libcore.rlib\"],\"executable\":null,\"fresh\":false}"
  echo '{"reason":"build-script-executed","package_id":"y","out_dir":"/x"}'
  case "$mode" in
    missing) ;;
    nullexe) echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":null,\"fresh\":false}" ;;
    mismatch) echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$CARGO_TARGET_DIR/release/deps/libra_governor-abc\",\"fresh\":false}" ;;
    backslash) echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"C:\\\\x\\\\libra-governor\",\"fresh\":false}" ;;
    wrongbin) echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"other-bin\"},\"executable\":\"$exe\",\"fresh\":false}" ;;
    ambiguous) for i in 1 2; do echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$exe\",\"fresh\":false}"; done ;;
    *) echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"$m\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$exe\",\"fresh\":$fresh}" ;;
  esac
  case "$mode" in
    exit_nonzero) echo '{"reason":"build-finished","success":false}'; exit 101 ;;
    unfinished) ;;
    failed_success) echo '{"reason":"build-finished","success":false}' ;;
    *) echo '{"reason":"build-finished","success":true}' ;;
  esac
else
  [ "$mode" = exit_nonzero ] && exit 101
fi
exit 0
S
cat > "$work/bin/shasum" <<'S'
#!/bin/sh
echo "stub-sha:$(cat "$3")  $3"
S
cat > "$work/bin/uname" <<'S'
#!/bin/sh
echo "${STUB_UNAME:-Linux}"
S
cat > "$work/bin/otool" <<'S'
#!/bin/sh
printf 'Load command 8\n      cmd LC_UUID\n  cmdsize 24\n     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n'
S
chmod +x "$work/bin/"*

PATH="$work/bin:$PATH"
export PATH HOME="$work/home" STUB_MANIFEST="$manifest"
unset CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_HOME CARGO_TARGET_DIR STUB_MODE STUB_CONFIG_TARGET

# run <name> [VAR=value ...] -- script args...   sets: rc out err log
run() {
  name=$1; shift
  tdir=$(mktemp -d "$work/t-$name.XXXXXX") || exit 2; mkdir -p "$tdir/target/release"
  echo stale-host > "$tdir/target/release/libra-governor"   # an old host binary already in place
  STUB_LOG="$tdir/log"; : >> "$STUB_LOG"; export STUB_LOG
  envs=""
  while [ "$1" != "--" ]; do envs="$envs $1"; shift; done; shift
  # shellcheck disable=SC2086
  env $envs "$work/repo/scripts/repro-build.sh" "$@" "$tdir/target" > "$tdir/out" 2> "$tdir/err"
  rc=$?
  out=$(cat "$tdir/out"); err=$(cat "$tdir/err"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
no_hash() { ! has "$out" "stub-sha:"; }
obs() { echo "  observed $1: rc=$rc reported=[$(printf '%s' "$out" | head -1 | cut -c1-40)]"; }

echo "script under test: $under_test"

run clean --
obs "clean (fresh build)"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && has "$out" "/target/release/libra-governor"; check "fresh build: hash of target/release/libra-governor is reported" $?
has "$err" "warning: stub diagnostic line"; check "fresh build: compiler diagnostics still reach stderr" $?
has "$log" "--locked" && has "$log" "--package libra-governor-cli" && has "$log" "--bin libra-governor" && has "$log" "--release"; check "fresh build: cargo is still invoked with the same package, bin, release and locked arguments" $?

run cached STUB_MODE=cached --
obs "cached (fresh=true)"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:stale-host"; check "cached build (fresh=true, same path): accepted and the existing file is reported" $?

for t in aarch64-apple-darwin "x86_64-apple-darwin"; do
  run "cfg-$t" STUB_CONFIG_TARGET="$t" --
  obs "config-selected triple $t (fresh=false)"
  [ "$rc" -ne 0 ] && no_hash; check "config triple $t: rejected, no hash reported (a stale host binary is never hashed)" $?
  has "$err" "$t"; check "config triple $t: message names the reported path" $?
  run "cfg-cached-$t" STUB_CONFIG_TARGET="$t" STUB_MODE=cached --
  [ "$rc" -ne 0 ] && no_hash; check "config triple $t with fresh=true: rejected, no hash" $?
done

run mismatch STUB_MODE=mismatch --
obs "executable elsewhere in target"
[ "$rc" -ne 0 ] && no_hash; check "executable path differs from target/release/libra-governor: rejected" $?
run missing STUB_MODE=missing --
[ "$rc" -ne 0 ] && no_hash; check "no compiler-artifact for the requested bin: rejected" $?
run nullexe STUB_MODE=nullexe --
[ "$rc" -ne 0 ] && no_hash; check "executable is null: rejected" $?
run ambiguous STUB_MODE=ambiguous --
[ "$rc" -ne 0 ] && no_hash; check "two artifacts for the bin (ambiguous): rejected" $?
run wrongbin STUB_MODE=wrongbin --
[ "$rc" -ne 0 ] && no_hash; check "artifact for a different bin name only: rejected" $?
run backslash STUB_MODE=backslash --
[ "$rc" -ne 0 ] && no_hash; check "escaped (backslash) executable path: rejected, not guessed" $?
run unfinished STUB_MODE=unfinished --
[ "$rc" -ne 0 ] && no_hash; check "no build-finished message: rejected" $?
run failed_success STUB_MODE=failed_success --
[ "$rc" -ne 0 ] && no_hash; check "build-finished success:false with exit 0: rejected" $?

run nonzero STUB_MODE=exit_nonzero --
obs "cargo exits 101"
[ "$rc" -eq 101 ] && no_hash; check "nonzero cargo exit: exit status preserved (101), stale host binary not reported" $?
has "$err" "warning: stub diagnostic line"; check "nonzero cargo exit: diagnostics still reach stderr" $?

run pf-clean -- --print-flags
[ "$rc" -eq 0 ] && has "$out" "CARGO_TARGET_DIR=" && has "$out" "RUSTFLAGS=--remap-path-prefix=" && ! has "$log" "cargo-invoked"; check "--print-flags unchanged and does not invoke cargo" $?
run flags-eff --
has "$log" "effective" || true
run envguard CARGO_BUILD_TARGET=aarch64-apple-darwin --
[ "$rc" -ne 0 ] && ! has "$log" "cargo-invoked"; check "earlier env guard still refuses before building" $?
run darwin STUB_UNAME=Darwin --
[ "$rc" -eq 0 ] && has "$out" "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F"; check "macOS branch still prints the uuid line" $?

echo "summary: pass=$pass fail=$fail (stubbed tools, synthetic tree $work)"
[ "$fail" -eq 0 ]
