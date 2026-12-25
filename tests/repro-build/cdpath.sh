#!/bin/sh
# Offline controls for an inherited CDPATH (HORO-2824).
#
# With CDPATH set, `cd DIR` for a relative DIR that does not start with ./ or ../ is searched in the
# CDPATH entries first, and when it is found there the shell prints the new directory on stdout. The
# recipe runs `cd` inside command substitutions on relative paths (`scripts/..` from a relative script
# invocation, a relative target-dir argument), so a same-named directory under CDPATH can be entered
# instead of the one under the caller's cwd, and the printed path lands in the captured value.
# These controls build a shadow tree next to the real one. `cargo`, `shasum`, `uname` and `otool` are stubs that
# log where they ran; no real toolchain, build or binary is involved. A pass is NOT evidence about a real build.
#
# Usage: tests/repro-build/cdpath.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "cdpath: no script at $under_test" >&2; exit 2; }
under_test=$(cd "$(dirname "$under_test")" && pwd -P)/$(basename "$under_test")

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-cdpath.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P)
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
  printf 'cargo_rustflags=%s\n' "$(printf '%s' "$RUSTFLAGS" | tr '\n' '~')"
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
unset CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_HOME CARGO_TARGET_DIR CDPATH

# real tree and a shadow tree. The shadow holds a same-named `scripts` (so `scripts/..` is a different
# directory, with its own cargo-visible root) and a same-named `tgt`.
mkdir -p "$work/repo/scripts" "$work/shadow/scripts" "$work/shadow/tgt" "$work/cwd"
cp "$under_test" "$work/repo/scripts/repro-build.sh"; chmod +x "$work/repo/scripts/repro-build.sh"
mkdir -p "$work/cwdtgt"

# run <name> <interp-or-empty> <cdpath-mode> <cwd> <script> [args...]
#   cdpath-mode: unset | none (not exported) | <value> (exported, may be empty via "EMPTY")
run() {
  name=$1; interp=$2; cdp=$3; cwd=$4; script=$5; shift 5
  cdir=$(mktemp -d "$work/case-$name.XXXXXX") || exit 2
  STUB_LOG="$cdir/log"; : >> "$STUB_LOG"; export STUB_LOG
  (
    cd "$cwd" || exit 97
    case $cdp in
      unset) unset CDPATH ;;
      EMPTY) CDPATH=''; export CDPATH ;;
      *) CDPATH=$cdp; export CDPATH ;;
    esac
    if [ -n "$interp" ]; then "$interp" "$script" "$@"; else "$script" "$@"; fi
  ) > "$cdir/out" 2> "$cdir/err"
  rc=$?
  out=$(cat "$cdir/out"); err=$(cat "$cdir/err"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
obs() { echo "  observed $1: rc=$rc $(printf '%s' "$log" | grep -E 'cargo_(pwd|target)=' | tr '\n' ' ' | sed "s#$work#W#g") hash=$(has "$out" stub-sha: && echo yes || echo no) err=$(printf '%s' "$err" | head -1 | sed "s#$work#W#g")"; }

echo "script under test: $under_test"

# Every case runs under each interpreter: the shebang shell (/bin/sh), dash and bash, whichever exist.
interps="SHEBANG"
for i in /bin/dash /bin/bash; do [ -x "$i" ] && interps="$interps $i"; done

for I in $interps; do
  ip=$I; [ "$I" = SHEBANG ] && ip=''
  tag=$(basename "$I")
  echo "== interpreter: $I"

  # reference: no CDPATH, relative script path, relative target, from $work/cwd.. the script is reached
  # through a relative path from the repo dir.
  # case R: cwd=repo, script "scripts/repro-build.sh" (relative, dirname "scripts"), target "tgt" (relative).
  run "ref-$tag" "$ip" unset "$work/repo" scripts/repro-build.sh tgt
  obs "reference (no CDPATH)"
  [ "$rc" -eq 0 ] && has "$log" "cargo_target=$work/repo/tgt" && has "$log" "cargo_pwd=$work/repo"; check "[$tag] reference: root and target are the caller's own directories" $?
  ref_out=$out; ref_log=$log

  for mode in "$work/shadow" ":$work/shadow" "$work/shadow:" "$work/nonexistent" "." EMPTY; do
    label=$mode; [ "$mode" = EMPTY ] && label="(empty)"; label=$(printf '%s' "$label" | sed "s#$work#W#g")
    # fresh target name per run so the "tgt" dir under repo already exists from the reference run (same state)
    run "cd-$tag" "$ip" "$mode" "$work/repo" scripts/repro-build.sh tgt
    obs "CDPATH=$label"
    [ "$rc" -eq 0 ] && [ "$out" = "$ref_out" ] && [ "$log" = "$ref_log" ]; check "[$tag] CDPATH=$label: identical to the no-CDPATH run (rc, stdout, cargo cwd/target/flags)" $?
  done

  # --print-flags: exact physical target and root in the printed flags
  run "pf-ref-$tag" "$ip" unset "$work/repo" scripts/repro-build.sh --print-flags tgt
  pf_ref=$out; pf_ref_rc=$rc
  [ "$pf_ref_rc" -eq 0 ] && has "$pf_ref" "CARGO_TARGET_DIR=$work/repo/tgt" && has "$pf_ref" "--remap-path-prefix=$work/repo=/src"; check "[$tag] --print-flags reference: exact target and root" $?
  run "pf-cd-$tag" "$ip" "$work/shadow" "$work/repo" scripts/repro-build.sh --print-flags tgt
  obs "--print-flags with CDPATH=shadow"
  [ "$rc" -eq "$pf_ref_rc" ] && [ "$out" = "$pf_ref" ]; check "[$tag] --print-flags under CDPATH=shadow: byte-identical output and status" $?
  ! has "$out" "$work/shadow"; check "[$tag] --print-flags under CDPATH=shadow: shadow path never appears" $?

  # root only: shadow holds `scripts` but the target is absolute, so only `scripts/..` can be misdirected
  mkdir -p "$work/abs-$tag"
  run "root-cd-$tag" "$ip" "$work/shadow" "$work/repo" scripts/repro-build.sh "$work/abs-$tag"
  obs "relative script, absolute target, CDPATH=shadow"
  [ "$rc" -eq 0 ] && has "$log" "cargo_pwd=$work/repo" && ! has "$log" "$work/shadow"; check "[$tag] root resolved from the script's own location, never the shadow root" $?

  # target only: absolute script path, relative target that also exists under the shadow
  run "tgt-cd-$tag" "$ip" "$work/shadow" "$work/repo" "$work/repo/scripts/repro-build.sh" tgt
  obs "absolute script, relative target, CDPATH=shadow"
  [ "$rc" -eq 0 ] && has "$log" "cargo_target=$work/repo/tgt" && ! has "$log" "$work/shadow"; check "[$tag] relative target resolved under the caller's cwd, never the shadow target" $?

  # failed cd keeps failing with the same non-zero status, with and without CDPATH
  : >> "$work/repo/afile"
  run "fail-ref-$tag" "$ip" unset "$work/repo" scripts/repro-build.sh afile; r0=$rc
  run "fail-cd-$tag" "$ip" "$work/shadow" "$work/repo" scripts/repro-build.sh afile; r1=$rc
  [ "$r0" -ne 0 ] && [ "$r0" -eq "$r1" ] && ! has "$log" cargo-invoked; check "[$tag] target that is a file: same non-zero status ($r0) with and without CDPATH, no cargo" $?
done

# existing guards keep their statuses with CDPATH set (whitespace, comma, LF) and the symlink case stays physical
nl='
'
mkdir -p "$work/g/a b" "$work/g/c,d" "$work/g/lf$nl" "$work/g/lf"
run g-space "" "$work/shadow" "$work/repo" scripts/repro-build.sh "$work/g/a b"
[ "$rc" -eq 2 ] && has "$err" whitespace && ! has "$log" cargo-invoked; check "whitespace guard unchanged under CDPATH (exit 2)" $?
run g-lf "" "$work/shadow" "$work/repo" scripts/repro-build.sh "$work/g/lf$nl"
[ "$rc" -eq 2 ] && has "$err" whitespace && ! has "$log" cargo-invoked; check "trailing-newline target still rejected under CDPATH (exit 2), sibling not used" $?
STUB_UNAME=Darwin; export STUB_UNAME
run g-comma "" "$work/shadow" "$work/repo" scripts/repro-build.sh "$work/g/c,d"
[ "$rc" -eq 2 ] && has "$err" comma && ! has "$log" cargo-invoked; check "comma guard unchanged under CDPATH on macOS (exit 2)" $?
run g-darwin "" "$work/shadow" "$work/repo" scripts/repro-build.sh tgt
[ "$rc" -eq 0 ] && has "$out" "uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F" && has "$out" "stub-sha:fresh"; check "macOS path under CDPATH still prints hash and uuid" $?
unset STUB_UNAME
mkdir -p "$work/real"; ln -s "$work/real" "$work/linkdir"
run g-sym "" "$work/shadow" "$work/repo" scripts/repro-build.sh "$work/linkdir"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$work/real" && ! has "$log" "cargo_target=$work/linkdir"; check "symlinked target resolves to its physical path under CDPATH" $?

# clean-environment control: env -i with only PATH/HOME and CDPATH explicitly absent runs the same as an inherited one
STUB_LOG="$work/log-clean"; : >> "$STUB_LOG"; export STUB_LOG
( cd "$work/repo" && env -i PATH="$PATH" HOME="$HOME" STUB_LOG="$STUB_LOG" scripts/repro-build.sh --print-flags tgt ) > "$work/out-clean" 2>/dev/null; rc=$?
( cd "$work/repo" && env -i PATH="$PATH" HOME="$HOME" STUB_LOG="$STUB_LOG" CDPATH="$work/shadow" scripts/repro-build.sh --print-flags tgt ) > "$work/out-clean2" 2>/dev/null; rc2=$?
[ "$rc" -eq 0 ] && [ "$rc" -eq "$rc2" ] && cmp -s "$work/out-clean" "$work/out-clean2"; check "clean environment (env -i): --print-flags identical with and without CDPATH" $?

echo "summary: pass=$pass fail=$fail (stubbed tools, synthetic fixtures $work)"
[ "$fail" -eq 0 ]
