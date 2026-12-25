#!/bin/sh
# Offline regression controls for the LC_UUID line the recipe prints on macOS (HORO-2824).
#
# `cargo`, `shasum`, `uname` and `otool` are stubs on PATH, the script under test is copied
# into a throwaway tree, and no real toolchain, build or binary is involved. The stub otool
# prints shapes modelled on `otool -l` output (a "Load command N" header, then `cmd`,
# `cmdsize` and a command-specific line); a pass shows how the script reacts to those modelled
# outputs. It is NOT evidence about any real binary or about real otool output.
#
# Usage: tests/repro-build/uuid-check.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "uuid-check: no script at $under_test" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-uuid-check.XXXXXX") || exit 2
fail=0
pass=0

mkdir -p "$work/bin" "$work/repo/scripts" "$work/home"
cp "$under_test" "$work/repo/scripts/repro-build.sh"
chmod +x "$work/repo/scripts/repro-build.sh"

cat > "$work/bin/cargo" <<'S'
#!/bin/sh
echo "cargo-invoked $*" >> "$STUB_LOG"
out="$CARGO_TARGET_DIR/release"
mkdir -p "$out"; echo fresh > "$out/libra-governor"
for a in "$@"; do
  if [ "$a" = "--message-format=json-render-diagnostics" ]; then
    echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/x/crates/cli/Cargo.toml\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$out/libra-governor\",\"fresh\":false}"
    echo '{"reason":"build-finished","success":true}'
  fi
done
S
cat > "$work/bin/shasum" <<'S'
#!/bin/sh
echo "stub-sha:$(cat "$3")  $3"
S
cat > "$work/bin/uname" <<'S'
#!/bin/sh
echo "${STUB_UNAME:-Darwin}"
S
# STUB_OTOOL selects the modelled otool -l behaviour.
cat > "$work/bin/otool" <<'S'
#!/bin/sh
echo "otool-invoked" >> "$STUB_LOG"
hdr() { printf 'Load command %s\n      cmd %s\n  cmdsize %s\n' "$1" "$2" "$3"; }
dylib() { hdr 9 LC_LOAD_DYLIB 56; printf '         name /usr/lib/libuuid.1.dylib (offset 24)\n'; }
uuidblock() { hdr 8 LC_UUID 24; printf '     uuid %s\n' "$1"; }
case "${STUB_OTOOL:-ok}" in
  ok)        hdr 1 LC_SEGMENT_64 72; uuidblock B61F1E5A-DA13-35F7-B007-D1B27B9B528F; dylib ;;
  lower)     uuidblock b61f1e5a-da13-35f7-b007-d1b27b9b528f ;;
  fail_empty) exit 1 ;;
  fail_partial) hdr 1 LC_SEGMENT_64 72; uuidblock B61F1E5A-DA13-35F7-B007-D1B27B9B528F; exit 1 ;;
  empty_ok)  : ;;
  missing)   hdr 1 LC_SEGMENT_64 72; dylib ;;
  nouuidline) hdr 8 LC_UUID 24; dylib ;;
  nouuidline_last) hdr 1 LC_SEGMENT_64 72; hdr 8 LC_UUID 24 ;;
  badformat) uuidblock NOT-A-UUID ;;
  short)     uuidblock B61F1E5A-DA13-35F7-B007 ;;
  twice)     uuidblock B61F1E5A-DA13-35F7-B007-D1B27B9B528F; uuidblock 11111111-2222-3333-4444-555555555555 ;;
  dup_same)  hdr 8 LC_UUID 24; printf '     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n' ;;
  dup_diff)  hdr 8 LC_UUID 24; printf '     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n     uuid 11111111-2222-3333-4444-555555555555\n' ;;
  trailing)  hdr 8 LC_UUID 24; printf '     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F extra\n' ;;
  trailing_dash) hdr 8 LC_UUID 24; printf '     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F-9\n' ;;
  ws_ok)     hdr 8 LC_UUID 24; printf '\t uuid\tB61F1E5A-DA13-35F7-B007-D1B27B9B528F  \t\n' ;;
  fail_7)    hdr 8 LC_UUID 24; printf '     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n'; exit 7 ;;
  later_uuid_first) hdr 8 LC_UUID 24; printf '     uuid %s\n' ""; uuidblock 11111111-2222-3333-4444-555555555555 ;;
esac
S
chmod +x "$work/bin/"*

PATH="$work/bin:$PATH"
export PATH HOME="$work/home"
unset CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_HOME CARGO_TARGET_DIR STUB_OTOOL STUB_UNAME

run() { # run <name> [VAR=value ...]
  name=$1; shift
  tdir=$(mktemp -d "$work/t-$name.XXXXXX") || exit 2; mkdir -p "$tdir/target"
  STUB_LOG="$tdir/log"; : >> "$STUB_LOG"; export STUB_LOG
  # shellcheck disable=SC2068
  env $@ "$work/repo/scripts/repro-build.sh" "$tdir/target" > "$tdir/out" 2> "$tdir/err"
  rc=$?
  out=$(cat "$tdir/out"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
obs() { echo "  observed $1: rc=$rc hash_line=$(has "$out" stub-sha: && echo yes || echo no) uuid_line=[$(printf '%s' "$out" | grep '^uuid ' | head -1)]"; }
rejected() { [ "$rc" -ne 0 ] && ! has "$out" "stub-sha:" && ! printf '%s' "$out" | grep -q '^uuid '; }

echo "script under test: $under_test"

run ok STUB_OTOOL=ok
obs "valid uppercase uuid"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && printf '%s\n' "$out" | grep -qx "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F"; check "valid output: hash line and the exact uuid line are printed" $?
[ "$(printf '%s\n' "$out" | sed -n 1p | cut -c1-9)" = "stub-sha:" ] && [ "$(printf '%s\n' "$out" | sed -n 2p | cut -c1-5)" = "uuid " ] && [ "$(printf '%s\n' "$out" | wc -l | tr -d ' ')" = 2 ]; check "valid output: exactly two lines, hash first then uuid (format unchanged)" $?
run lower STUB_OTOOL=lower
[ "$rc" -eq 0 ] && printf '%s\n' "$out" | grep -qx "uuid b61f1e5a-da13-35f7-b007-d1b27b9b528f"; check "valid lowercase uuid is accepted and printed unchanged" $?

run fail_empty STUB_OTOOL=fail_empty
obs "otool exits 1, no output"
rejected; check "otool fails with no output: rejected, nothing reported" $?
run fail_partial STUB_OTOOL=fail_partial
obs "otool exits 1 after printing a valid-looking LC_UUID block"
rejected; check "otool fails after partial output: rejected, partial uuid not reported" $?
run empty_ok STUB_OTOOL=empty_ok
obs "otool exits 0 with no output"
rejected; check "otool exits 0 with empty output: rejected" $?
run missing STUB_OTOOL=missing
obs "no LC_UUID command"
rejected; check "missing LC_UUID: rejected" $?
run nouuidline STUB_OTOOL=nouuidline
obs "LC_UUID without a uuid line, later dylib name contains 'uuid'"
rejected; check "LC_UUID block without uuid line: later unrelated 'uuid' text is not used" $?
run nouuidline_last STUB_OTOOL=nouuidline_last
rejected; check "LC_UUID block without uuid line at end of output: rejected" $?
run badformat STUB_OTOOL=badformat
rejected; check "malformed uuid value: rejected" $?
run short STUB_OTOOL=short
rejected; check "truncated uuid value: rejected" $?
run twice STUB_OTOOL=twice
rejected; check "two LC_UUID commands (ambiguous): rejected" $?
run later_uuid_first STUB_OTOOL=later_uuid_first
obs "empty uuid in the first LC_UUID, a second one follows"
rejected; check "empty uuid then a later LC_UUID: rejected, later one not substituted" $?

run dup_same STUB_OTOOL=dup_same
obs "two identical uuid lines in one LC_UUID block"
rejected; check "second uuid line in one LC_UUID block (identical value): rejected" $?
run dup_diff STUB_OTOOL=dup_diff
rejected; check "second uuid line in one LC_UUID block (different value): rejected" $?
run trailing STUB_OTOOL=trailing
obs "trailing field on the uuid line"
rejected; check "trailing field after the uuid value: rejected" $?
run trailing_dash STUB_OTOOL=trailing_dash
rejected; check "extra characters glued to the uuid value: rejected" $?
run ws_ok STUB_OTOOL=ws_ok
[ "$rc" -eq 0 ] && printf '%s\n' "$out" | grep -qx "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F"; check "tabs and trailing blanks around a valid uuid line are accepted" $?
run fail_7 STUB_OTOOL=fail_7
[ "$rc" -eq 7 ] && ! has "$out" "stub-sha:"; check "otool exit status 7 is propagated unchanged (not replaced by 3), nothing printed" $?
run fail_1 STUB_OTOOL=fail_empty
[ "$rc" -eq 1 ]; check "otool exit status 1 is propagated unchanged" $?
run empty_exit3 STUB_OTOOL=missing
[ "$rc" -eq 3 ]; check "missing LC_UUID exits 3" $?

run linux STUB_UNAME=Linux STUB_OTOOL=fail_empty
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && ! printf '%s' "$out" | grep -q '^uuid ' && ! has "$log" "otool-invoked"; check "non-Darwin: no otool call, hash only, exit 0 (behaviour unchanged)" $?

echo "summary: pass=$pass fail=$fail (stubbed tools, synthetic tree $work)"
[ "$fail" -eq 0 ]
