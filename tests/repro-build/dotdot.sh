#!/bin/sh
# Offline controls for a target path that mixes a symlink with `..` (HORO-2824).
#
# `cd link/..` is resolved lexically by the shell (to link's parent as written), while `mkdir -p link/../out`
# and cargo traverse the filesystem (to the parent of link's *target*). So `$(cd T && pwd -P)` can name a
# different directory than the one mkdir created and the kernel reaches. The fixtures sit in ONE fresh tree;
# `cargo`, `shasum`, `uname` and `otool` are stubs. The destination is proven independently with python
# (os.path.realpath and os.stat inode, both kernel/filesystem semantics) and by where the stub build wrote.
# A pass is NOT evidence about a real build.
#
# Usage: tests/repro-build/dotdot.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "dotdot: no script at $under_test" >&2; exit 2; }
under_test=$(cd "$(dirname "$under_test")" && pwd -P)/$(basename "$under_test")

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-dotdot.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P)
fail=0
pass=0

mkdir -p "$work/bin" "$work/home"
cat > "$work/bin/cargo" <<'S'
#!/bin/sh
tdir=$CARGO_TARGET_DIR
{
  echo "cargo-invoked"
  printf 'cargo_target=%s\n' "$tdir"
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

# caller/link -> caller/real/deep; caller/out and caller/real/out both exist (marker files tell them apart)
C="$work/caller"
mkdir -p "$C/real/deep" "$C/out" "$C/real/out" "$C/repo/scripts"
ln -s real/deep "$C/link"
echo caller-out > "$C/out/MARK"; echo real-out > "$C/real/out/MARK"
cp "$under_test" "$C/repo/scripts/repro-build.sh"; chmod +x "$C/repo/scripts/repro-build.sh"
S="$C/repo/scripts/repro-build.sh"

# independent oracle: filesystem traversal (python, not the shell's cd)
fsreal() { ( cd "$C" && python3 -c 'import os,sys; print(os.path.realpath(sys.argv[1]))' "$1" ); }
fsino() { ( cd "$C" && python3 -c 'import os,sys; print(os.stat(sys.argv[1]).st_ino)' "$1" ); }
echo "oracle: link/../out realpath=$(fsreal link/../out | sed "s#$work#W#") inode=$(fsino link/../out) (caller/out inode=$(fsino out), real/out inode=$(fsino real/out))"
exp=$(fsreal link/../out)
[ "$exp" = "$C/real/out" ] || { echo "dotdot: oracle does not point at caller/real/out ($exp)" >&2; exit 2; }

run() { # name envtarget cwd args...
  name=$1; envt=$2; cwd=$3; shift 3
  STUB_LOG="$work/log-$name"; : > "$STUB_LOG"; export STUB_LOG
  ( cd "$cwd" || exit 97
    if [ "$envt" != NONE ]; then CARGO_TARGET_DIR=$envt; export CARGO_TARGET_DIR; fi
    "$S" "$@" ) > "$work/out-$name" 2> "$work/err-$name"
  rc=$?
  out=$(cat "$work/out-$name"); err=$(cat "$work/err-$name"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
w() { sed "s#$work#W#g"; }

echo "script under test: $under_test"
for mode in explicit env; do
  for T in "link/../out" "$C/link/../out"; do
    tag="$mode:$(printf '%s' "$T" | sed "s#$work#W#")"
    exp=$(fsreal "$T")
    if [ "$mode" = explicit ]; then envt=NONE; else envt=$T; fi
    # --print-flags
    if [ "$mode" = explicit ]; then run pf "$envt" "$C" --print-flags "$T"; else run pf "$envt" "$C" --print-flags; fi
    echo "  observed [$tag] --print-flags: rc=$rc $(printf '%s' "$out" | head -1 | w) | expected CARGO_TARGET_DIR=$(printf '%s' "$exp" | w)"
    [ "$rc" -eq 0 ] && [ "$(printf '%s\n' "$out" | head -1)" = "CARGO_TARGET_DIR=$exp" ] && has "$out" "-Wl,-oso_prefix" || true
    [ "$rc" -eq 0 ] && [ "$(printf '%s\n' "$out" | head -1)" = "CARGO_TARGET_DIR=$exp" ]; check "[$tag] --print-flags names the filesystem-resolved target" $?
    # stub build; the stub writes release/libra-governor under whatever target it was told
    if [ "$mode" = explicit ]; then run b "$envt" "$C" "$T"; else run b "$envt" "$C"; fi
    echo "  observed [$tag] build: rc=$rc $(printf '%s' "$log" | grep cargo_target | w)"
    [ "$rc" -eq 0 ] && has "$log" "cargo_target=$exp" && has "$out" "stub-sha:fresh"; check "[$tag] stub build runs in the filesystem-resolved target" $?
    [ -f "$exp/release/libra-governor" ]; check "[$tag] independent: build output exists under $(printf '%s' "$exp" | w)" $?
  done
done
[ ! -e "$C/out/release" ]; check "independent: caller/out (the lexical lookalike) never received build output" $?
[ -f "$C/real/out/release/libra-governor" ]; check "independent: caller/real/out received build output" $?

# a name that exists only through the symlink traversal: mkdir -p creates it under real/, so it must be the target
run n1 NONE "$C" "link/../fresh1"
echo "  observed fresh dir via link/..: rc=$rc $(printf '%s' "$log" | grep cargo_target | w); real/fresh1=$([ -d "$C/real/fresh1" ] && echo yes || echo no) caller/fresh1=$([ -d "$C/fresh1" ] && echo yes || echo no)"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/real/fresh1" && [ -d "$C/real/fresh1" ] && [ ! -e "$C/fresh1" ]; check "new directory created by mkdir -p is the one reported and built in" $?

# unchanged cases: caller-relative, plain, symlink target, no-link dotdot
run p1 NONE "$C" "out"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/out"; check "plain relative target resolved from caller's cwd" $?
run p2 NONE "$C" "link"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/real/deep"; check "symlink target resolves to its physical directory" $?
run p3 NONE "$C" "real/deep/../out"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/real/out"; check "dotdot without a symlink unchanged" $?
run p4 NONE "$C/real" "../out"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/out"; check "leading ../ from a subdirectory unchanged (caller-relative)" $?
run p5 NONE "$C/real" "./deep/../../out"
[ "$rc" -eq 0 ] && has "$log" "cargo_target=$C/out"; check "./ prefixed dotdot chain without a symlink unchanged" $?

# errors keep failing (status recorded for base/patched comparison)
: > "$C/afile"; : > "$C/real/afile2"
run e1 NONE "$C" "link/../afile2"; r1=$rc; echo "  observed target is a file via link/..: rc=$r1"; run e1b NONE "$C" "afile"; r1b=$rc; echo "  observed plain file target: rc=$r1b"
[ "$r1" -ne 0 ] && [ "$r1b" -ne 0 ] && ! has "$log" cargo-invoked; check "target that is a file: fails before cargo" $?
run e2 NONE "$C" "nolink/../out"; r2=$rc; echo "  observed missing-link dotdot: rc=$r2 $(printf '%s' "$log" | grep cargo_target | w)"
run e3 NONE "$C" "link/../a b"
mkdir -p "$C/real/a b"; run e3 NONE "$C" "link/../a b"
echo "  observed whitespace via link/..: rc=$rc"
[ "$rc" -eq 2 ] && has "$err" whitespace && ! has "$log" cargo-invoked; check "whitespace guard applies to the resolved path (exit 2)" $?
mkdir -p "$C/real/c,d"; STUB_UNAME=Darwin; export STUB_UNAME
run e4 NONE "$C" "link/../c,d"
echo "  observed comma via link/.. (Darwin stub): rc=$rc"
[ "$rc" -eq 2 ] && has "$err" comma && ! has "$log" cargo-invoked; check "comma guard applies to the resolved path on macOS (exit 2)" $?
unset STUB_UNAME

# script-root policy probe (recorded, not asserted as right or wrong): script reached through a symlinked scripts dir
mkdir -p "$C/viaroot"; ln -s "$C/repo/scripts" "$C/viaroot/lnk"
run r1 NONE "$C/viaroot" --print-flags "$C/out"
echo "  observed script-root via symlinked dir (lnk/..): rc=$rc $(printf '%s' "$out" | sed -n 2p | w)"
printf '%s\n' "$out" > "$work/rootpolicy.txt"

echo "summary: pass=$pass fail=$fail (stubbed tools, one fixture tree $work)"
[ "$fail" -eq 0 ]
