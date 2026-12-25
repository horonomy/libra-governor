#!/bin/sh
# Offline controls for directory names ending in a newline (HORO-2824).
#
# `$(cd DIR && pwd -P)` strips trailing newlines, so a real directory whose name ends in a
# newline silently becomes a different sibling directory. These controls build harmless fixture
# directories (a real one ending in a newline and, next to it, an ordinary sibling of the same
# name without it). `cargo`, `shasum`, `uname` and `otool` are stubs that log where they ran;
# no real toolchain, build or binary is involved. A pass is NOT evidence about a real build.
#
# Usage: tests/repro-build/lf-path.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "lf-path: no script at $under_test" >&2; exit 2; }
under_test=$(cd "$(dirname "$under_test")" && pwd -P)/$(basename "$under_test")

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-lf-path.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P)
nl='
'
fail=0
pass=0

mkdir -p "$work/bin" "$work/home"
cat > "$work/bin/cargo" <<'S'
#!/bin/sh
here_pwd=$(pwd -P; echo x); here_pwd=${here_pwd%x}
tdir=$CARGO_TARGET_DIR
{
  echo "cargo-invoked"
  printf 'cargo_pwd=%s\n' "$(printf '%s' "$here_pwd" | tr '\n' '~')"
  printf 'cargo_target=%s\n' "$(printf '%s' "$tdir" | tr '\n' '~')"
} >> "$STUB_LOG"
out="$tdir/release"; mkdir -p "$out"; echo fresh > "$out/libra-governor"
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

# mkroot <dir>: a throwaway repo layout whose scripts dir holds the script under test
mkroot() { mkdir -p "$1/scripts" && cp "$under_test" "$1/scripts/repro-build.sh" && chmod +x "$1/scripts/repro-build.sh"; }

# exec <name> <script-path> <cwd> [-- args...] : runs it, sets rc out err log
exec_it() {
  name=$1; script=$2; cwd=$3; shift 3
  cdir=$(mktemp -d "$work/case-$name.XXXXXX") || exit 2
  STUB_LOG="$cdir/log"; : >> "$STUB_LOG"; export STUB_LOG
  ( cd "$cwd" && "$script" "$@" ) > "$cdir/out" 2> "$cdir/err"
  rc=$?
  out=$(cat "$cdir/out"); err=$(cat "$cdir/err"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
refused() { [ "$rc" -eq 2 ] && ! has "$log" cargo-invoked && ! has "$out" "stub-sha:" && ! has "$out" "RUSTFLAGS="; }
obs() { echo "  observed $1: rc=$rc $(printf '%s' "$log" | grep -E 'cargo_(pwd|target)=' | tr '\n' ' ' | sed "s#$work#W#g") hash=$(has "$out" stub-sha: && echo yes || echo no)"; }

echo "script under test: $under_test"
mkroot "$work/repo"
S="$work/repo/scripts/repro-build.sh"

# 1 normal target
mkdir -p "$work/n1/tgt"
exec_it normal "$S" "$work" "$work/n1/tgt"
obs "normal target"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && has "$log" "cargo_target=$work/n1/tgt"; check "normal target: builds in exactly that directory" $?

# 2 target is a real directory whose name ends in LF, with an ordinary sibling of the same name
mkdir -p "$work/n2/t" "$work/n2/t$nl"
exec_it lf "$S" "$work" "$work/n2/t$nl"
obs "target ending in LF (sibling 't' exists)"
refused; check "target ending in LF: rejected (exit 2) before cargo, never replaced by its sibling" $?
has "$err" "whitespace"; check "target ending in LF: rejected by the whitespace guard message" $?

# 3 symlink resolving to the LF directory
ln -s "t$nl" "$work/n2/link"
exec_it lflink "$S" "$work" "$work/n2/link"
obs "symlink resolving to the LF directory"
refused; check "symlink resolving to a directory ending in LF: rejected on the physical path" $?

# 4 --print-flags with LF target / normal target
exec_it pflf "$S" "$work" --print-flags "$work/n2/t$nl"
obs "--print-flags with LF target"
refused; check "--print-flags, target ending in LF: rejected (exit 2), no flags printed" $?
exec_it pfnorm "$S" "$work" --print-flags "$work/n1/tgt"
[ "$rc" -eq 0 ] && has "$out" "CARGO_TARGET_DIR=$work/n1/tgt" && has "$out" "RUSTFLAGS=--remap-path-prefix=" && ! has "$log" cargo-invoked; check "--print-flags, normal target: unchanged output, cargo not invoked" $?

# 5 interior newline (already refused by the whitespace guard) stays refused
mkdir -p "$work/n5/a${nl}b"
exec_it inner "$S" "$work" "$work/n5/a${nl}b"
refused; check "newline inside the target path: still rejected (exit 2)" $?

# 6 repo root whose own name ends in LF, ordinary sibling root exists
mkroot "$work/r6"; mkroot "$work/r6$nl"
exec_it rootlf "$work/r6$nl/scripts/repro-build.sh" "$work" "$work/n1/tgt"
obs "repo root ending in LF (sibling root exists)"
refused; check "repo root ending in LF: rejected (exit 2), the sibling root is not used" $?

# 7 repo root ending in LF without a sibling: must not succeed either
mkroot "$work/r7$nl"
exec_it rootlf2 "$work/r7$nl/scripts/repro-build.sh" "$work" "$work/n1/tgt"
[ "$rc" -ne 0 ] && ! has "$log" cargo-invoked && ! has "$out" "stub-sha:"; check "repo root ending in LF, no sibling: still fails before cargo" $?

# 8 the script's own directory ending in LF (real directory, no sibling): the script path is not part of the
#   flags and `dirname` handling is unchanged, so this still fails closed before cargo
mkdir -p "$work/r8/scripts$nl" && cp "$under_test" "$work/r8/scripts$nl/repro-build.sh" && chmod +x "$work/r8/scripts$nl/repro-build.sh"
exec_it scriptlf "$work/r8/scripts$nl/repro-build.sh" "$work" "$work/n1/tgt"
[ "$rc" -ne 0 ] && ! has "$log" cargo-invoked && ! has "$out" "stub-sha:"; check "script directory ending in LF: fails before cargo (behaviour unchanged, fail closed)" $?

# 9 cwd semantics: a relative target is resolved from the caller's cwd; failed cd still fails
mkdir -p "$work/n9/rel"
exec_it rel "$S" "$work/n9" rel
obs "relative target from the caller's cwd"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$work/n9/rel"; check "relative target: resolved from the caller's cwd as before" $?
mkdir -p "$work/n9/blocker"; : >> "$work/n9/blocker/file"
exec_it nocd "$S" "$work/n9" "$work/n9/blocker/file/deeper"
[ "$rc" -ne 0 ] && ! has "$log" cargo-invoked; check "target below a regular file (mkdir cannot succeed): still fails before cargo" $?
: >> "$work/n9/afile"
exec_it notdir "$S" "$work/n9" "$work/n9/afile"
[ "$rc" -ne 0 ] && ! has "$log" cargo-invoked; check "target that is a file: still fails before cargo" $?

# 9b failed-cd handling: an existing directory that cannot be entered still ends the script before cargo,
#    with the same status as the previous implementation (recorded in $work/cd-status for comparison)
mkdir -p "$work/n9/locked" && chmod 000 "$work/n9/locked"
exec_it lockedcd "$S" "$work/n9" "$work/n9/locked"
echo "$rc" > "$work/cd-status"
chmod 755 "$work/n9/locked"
[ "$rc" -ne 0 ] && ! has "$log" cargo-invoked && ! has "$out" "stub-sha:"; check "target that cannot be entered (cd fails after mkdir -p succeeds): fails before cargo" $?
echo "  observed failed-cd exit status: $rc"

# 10 existing guards unchanged
mkdir -p "$work/n10/a b"
exec_it space "$S" "$work" "$work/n10/a b"
[ "$rc" -eq 2 ] && has "$err" "whitespace" && ! has "$log" cargo-invoked; check "whitespace guard unchanged (exit 2)" $?
mkdir -p "$work/n10/c,d"
exec_it comma "$S" "$work" "$work/n10/c,d"
[ "$rc" -eq 0 ] && has "$log" cargo-invoked; check "comma path on non-macOS unchanged (accepted)" $?
STUB_UNAME=Darwin; export STUB_UNAME
exec_it commad "$S" "$work" "$work/n10/c,d"
[ "$rc" -eq 2 ] && has "$err" "comma" && ! has "$log" cargo-invoked; check "comma guard on macOS unchanged (exit 2)" $?
exec_it darwin "$S" "$work" "$work/n1/tgt"
[ "$rc" -eq 0 ] && has "$out" "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F"; check "macOS path with a normal target still prints hash and uuid" $?
unset STUB_UNAME

echo "summary: pass=$pass fail=$fail (stubbed tools, synthetic fixtures $work)"
[ "$fail" -eq 0 ]
