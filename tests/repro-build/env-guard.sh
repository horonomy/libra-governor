#!/bin/sh
# Offline regression controls for scripts/repro-build.sh environment guards (HORO-2824).
#
# Everything here is synthetic: `cargo`, `shasum`, `uname` and `otool` are stubs on PATH,
# the script under test is copied into a throwaway tree, and no real toolchain, build,
# binary or network is involved. A pass shows how the recipe script reacts to inherited
# cargo environment variables; it is NOT evidence about any real binary.
#
# Usage: tests/repro-build/env-guard.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "env-guard: no script at $under_test" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-env-guard.XXXXXX") || exit 2
fail=0
pass=0

mkdir -p "$work/bin" "$work/repo/scripts" "$work/home"
cp "$under_test" "$work/repo/scripts/repro-build.sh"
chmod +x "$work/repo/scripts/repro-build.sh"

# Models the two documented cargo behaviours under test: with a build target the artifact
# goes to <target-dir>/<triple>/release, and CARGO_ENCODED_RUSTFLAGS wins over RUSTFLAGS.
cat > "$work/bin/cargo" <<'S'
#!/bin/sh
echo "cargo-invoked $*" >> "$STUB_LOG"
echo "build_target=${CARGO_BUILD_TARGET-<unset>}" >> "$STUB_LOG"
if [ "${CARGO_ENCODED_RUSTFLAGS+set}" = set ]; then
  echo "effective_flags=encoded:$CARGO_ENCODED_RUSTFLAGS" >> "$STUB_LOG"
elif [ "${RUSTFLAGS+set}" = set ]; then
  echo "effective_flags=rustflags:$RUSTFLAGS" >> "$STUB_LOG"
else
  echo "effective_flags=none" >> "$STUB_LOG"
fi
out="$CARGO_TARGET_DIR/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}release"
mkdir -p "$out"
echo fresh > "$out/libra-governor"
for a in "$@"; do
  if [ "$a" = "--message-format=json-render-diagnostics" ]; then
    echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/x/crates/cli/Cargo.toml\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$out/libra-governor\",\"fresh\":false}"
    echo '{"reason":"build-finished","success":true}'
  fi
done
S
cat > "$work/bin/shasum" <<'S'
#!/bin/sh
# shasum -a 256 <file>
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
export PATH HOME="$work/home"
unset CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_HOME CARGO_TARGET_DIR

# run <name> [VAR=value ...] -- script args...   sets: rc, out, err, log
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
check() { # check <label> <condition-exit>
  if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi
}
has() { printf '%s' "$1" | grep -qF -- "$2"; }

echo "script under test: $under_test"

run clean --
echo "  observed clean: rc=$rc out=[$out]"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh"; check "clean env builds and reports the fresh binary" $?
has "$log" "effective_flags=rustflags:--remap-path-prefix="; check "clean env: recipe RUSTFLAGS are the effective flags" $?

for tgt in aarch64-apple-darwin x86_64-apple-darwin; do
  run "tgt-$tgt" CARGO_BUILD_TARGET="$tgt" --
  echo "  observed CARGO_BUILD_TARGET=$tgt: rc=$rc reported=[$out] cargo_invoked=$(has "$log" cargo-invoked && echo yes || echo no)"
  [ "$rc" -ne 0 ] && ! has "$out" "stub-sha:"; check "CARGO_BUILD_TARGET=$tgt: refuses, reports no hash" $?
  ! has "$log" "cargo-invoked"; check "CARGO_BUILD_TARGET=$tgt: refuses before building" $?
  has "$err" "CARGO_BUILD_TARGET"; check "CARGO_BUILD_TARGET=$tgt: message names the variable" $?
done
run tgt-empty CARGO_BUILD_TARGET= --
[ "$rc" -ne 0 ] && ! has "$out" "stub-sha:"; check "CARGO_BUILD_TARGET set but empty: refuses (fail closed)" $?

run enc "CARGO_ENCODED_RUSTFLAGS=-Copt-level=0" --
echo "  observed CARGO_ENCODED_RUSTFLAGS set: rc=$rc cargo_invoked=$(has "$log" cargo-invoked && echo yes || echo no) $(printf '%s' "$log" | grep effective_flags)"
[ "$rc" -ne 0 ] && ! has "$out" "stub-sha:"; check "CARGO_ENCODED_RUSTFLAGS: refuses, reports no hash" $?
! has "$log" "cargo-invoked"; check "CARGO_ENCODED_RUSTFLAGS: refuses before building" $?
has "$err" "CARGO_ENCODED_RUSTFLAGS"; check "CARGO_ENCODED_RUSTFLAGS: message names the variable" $?
run enc-empty CARGO_ENCODED_RUSTFLAGS= --
[ "$rc" -ne 0 ] && ! has "$log" "cargo-invoked"; check "CARGO_ENCODED_RUSTFLAGS set but empty (means no flags): refuses" $?

run pf-clean -- --print-flags
[ "$rc" -eq 0 ] && has "$out" "CARGO_TARGET_DIR=" && has "$out" "RUSTFLAGS=--remap-path-prefix="; check "--print-flags in a clean env still prints the recipe flags" $?
run pf-tgt CARGO_BUILD_TARGET=aarch64-apple-darwin -- --print-flags
[ "$rc" -ne 0 ] && ! has "$out" "RUSTFLAGS="; check "--print-flags with CARGO_BUILD_TARGET set: refuses, prints no flags" $?
run pf-enc CARGO_ENCODED_RUSTFLAGS=-Cx -- --print-flags
[ "$rc" -ne 0 ] && ! has "$out" "RUSTFLAGS="; check "--print-flags with CARGO_ENCODED_RUSTFLAGS set: refuses, prints no flags" $?

run other CARGO_INCREMENTAL=0 CARGO_TERM_COLOR=never --
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh"; check "unrelated cargo variables do not trigger the guard" $?

run darwin STUB_UNAME=Darwin --
[ "$rc" -eq 0 ] && has "$out" "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F" && has "$log" "cargo-invoked"; check "macOS branch (stub uname/otool) still builds and prints the uuid line" $?

echo "summary: pass=$pass fail=$fail (stubbed tools, synthetic tree $work)"
[ "$fail" -eq 0 ]
