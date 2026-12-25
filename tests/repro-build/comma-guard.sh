#!/bin/sh
# Offline controls for a comma in the physical target directory on macOS (HORO-2824).
#
# The recipe passes `-C link-arg=-Wl,-oso_prefix,<target-dir>`. A compiler driver splits a
# `-Wl,` argument at every comma, so a target directory containing a comma cannot arrive at
# the linker as one prefix. `cargo`, `shasum`, `uname` and `otool` are stubs; the stub cargo
# MODELS that comma splitting (it is not a real clang or ld) and records whether the prefix
# arrived whole. A pass shows how the script reacts in this model; it is NOT evidence about a
# real linker or a real build.
#
# Usage: tests/repro-build/comma-guard.sh [path-to-repro-build.sh]
set -u

here=$(cd "$(dirname "$0")" && pwd -P)
under_test="${1:-$here/../../scripts/repro-build.sh}"
[ -f "$under_test" ] || { echo "comma-guard: no script at $under_test" >&2; exit 2; }

work=$(mktemp -d "${TMPDIR:-/tmp}/repro-build-comma-guard.XXXXXX") || exit 2
work=$(cd "$work" && pwd -P)
fail=0
pass=0

mkdir -p "$work/bin" "$work/repo/scripts" "$work/home"
cp "$under_test" "$work/repo/scripts/repro-build.sh"
chmod +x "$work/repo/scripts/repro-build.sh"

cat > "$work/bin/cargo" <<'S'
#!/bin/sh
echo "cargo-invoked" >> "$STUB_LOG"
json=0
for a in "$@"; do [ "$a" = "--message-format=json-render-diagnostics" ] && json=1; done
# Model of a compiler driver: split every link-arg=-Wl,... value at commas.
case "$RUSTFLAGS" in
  *"link-arg=-Wl,"*)
    wl=${RUSTFLAGS#*link-arg=-Wl,}; wl=${wl%% *}
    oldifs=$IFS; IFS=,; set -- $wl; IFS=$oldifs
    n=$#; first=$1; shift; rest="$*"
    echo "ld_args=$n first=$first prefix=$rest" >> "$STUB_LOG"
    if [ "$first" = "-oso_prefix" ] && [ "$n" = 2 ] && [ "$rest" = "$CARGO_TARGET_DIR" ]; then
      echo "prefix_intact=yes" >> "$STUB_LOG"
    else
      echo "prefix_intact=NO" >> "$STUB_LOG"
    fi ;;
  *) echo "no_wl_arg" >> "$STUB_LOG" ;;
esac
out="$CARGO_TARGET_DIR/release"; mkdir -p "$out"; echo fresh > "$out/libra-governor"
if [ "$json" = 1 ]; then
  echo "{\"reason\":\"compiler-artifact\",\"manifest_path\":\"/x/crates/cli/Cargo.toml\",\"target\":{\"kind\":[\"bin\"],\"crate_types\":[\"bin\"],\"name\":\"libra-governor\"},\"executable\":\"$out/libra-governor\",\"fresh\":false}"
  echo '{"reason":"build-finished","success":true}'
fi
S
cat > "$work/bin/shasum" <<'S'
#!/bin/sh
echo "stub-sha:$(cat "$3")  $3"
S
cat > "$work/bin/uname" <<'S'
#!/bin/sh
echo "${STUB_UNAME:-Darwin}"
S
cat > "$work/bin/otool" <<'S'
#!/bin/sh
printf 'Load command 8\n      cmd LC_UUID\n  cmdsize 24\n     uuid B61F1E5A-DA13-35F7-B007-D1B27B9B528F\n'
S
chmod +x "$work/bin/"*

PATH="$work/bin:$PATH"
export PATH HOME="$work/home"
unset CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_HOME CARGO_TARGET_DIR STUB_UNAME

# run <name> <target-arg|-> [VAR=value ...] -- [script flags]
# Creates $work/t-<name>/ and passes the target argument (relative to it) unless it is "-".
run() {
  name=$1; targ=$2; shift 2
  # Case directories keep predictable names (assertions refer to them). Nothing is deleted, and a reused
  # name is refused so one case can never overwrite the evidence of another.
  case " ${used_cases-} " in *" $name "*) echo "comma-guard: case name reused: $name" >&2; exit 2 ;; esac
  used_cases="${used_cases-} $name"
  tdir="$work/t-$name"; mkdir -p "$tdir"
  STUB_LOG="$tdir/log"; : >> "$STUB_LOG"; export STUB_LOG
  envs=""
  while [ "$1" != "--" ]; do envs="$envs $1"; shift; done; shift
  if [ "$targ" = "-" ]; then
    # shellcheck disable=SC2086
    env $envs "$work/repo/scripts/repro-build.sh" "$@" > "$tdir/out" 2> "$tdir/err"
  else
    # shellcheck disable=SC2086
    env $envs "$work/repo/scripts/repro-build.sh" "$@" "$tdir/$targ" > "$tdir/out" 2> "$tdir/err"
  fi
  rc=$?
  out=$(cat "$tdir/out"); err=$(cat "$tdir/err"); log=$(cat "$STUB_LOG")
}
check() { if [ "$2" -eq 0 ]; then pass=$((pass + 1)); echo "PASS $1"; else fail=$((fail + 1)); echo "FAIL $1"; fi; }
has() { printf '%s' "$1" | grep -qF -- "$2"; }
obs() { echo "  observed $1: rc=$rc cargo=$(has "$log" cargo-invoked && echo yes || echo no) $(printf '%s' "$log" | grep prefix_intact | head -1) hash=$(has "$out" stub-sha: && echo yes || echo no)"; }
refused() { [ "$rc" -eq 2 ] && ! has "$log" cargo-invoked && ! has "$out" "stub-sha:" && ! has "$out" "RUSTFLAGS="; }

echo "script under test: $under_test"

mkdir -p "$work/t-normal/tgt"
run normal tgt --
obs "normal target path (macOS model)"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && has "$log" "prefix_intact=yes"; check "normal path: builds, hashes, and the modelled linker sees the whole prefix" $?

mkdir -p "$work/t-comma/x"
run comma "a,b" --
obs "comma target argument (macOS model)"
refused; check "comma in the target argument: refused (exit 2) before building, no hash" $?
has "$err" "comma"; check "comma in the target argument: message names the comma" $?

run comma-env - CARGO_TARGET_DIR="$work/t-comma-env/e,f" --
obs "comma target via CARGO_TARGET_DIR"
refused; check "comma via CARGO_TARGET_DIR: refused (exit 2) before building" $?

# a symlink whose physical target contains a comma
mkdir -p "$work/t-link/real,dir"; ln -s "real,dir" "$work/t-link/link"
STUB_LOG="$work/t-link/log"; : >> "$STUB_LOG"; export STUB_LOG
env "$work/repo/scripts/repro-build.sh" "$work/t-link/link" > "$work/t-link/out" 2> "$work/t-link/err"; rc=$?
out=$(cat "$work/t-link/out"); err=$(cat "$work/t-link/err"); log=$(cat "$STUB_LOG")
obs "symlink (no comma in its own name) resolving to a comma directory"
refused; check "symlink resolving to a comma path: refused on the physical path" $?

# a symlink with a comma in its NAME resolving to a path without one
mkdir -p "$work/t-link2/realdir"; ln -s "realdir" "$work/t-link2/l,ink"
STUB_LOG="$work/t-link2/log"; : >> "$STUB_LOG"; export STUB_LOG
env "$work/repo/scripts/repro-build.sh" "$work/t-link2/l,ink" > "$work/t-link2/out" 2> "$work/t-link2/err"; rc=$?
out=$(cat "$work/t-link2/out"); log=$(cat "$STUB_LOG")
obs "symlink named with a comma resolving to a comma-free directory"
[ "$rc" -eq 0 ] && has "$log" "prefix_intact=yes" && has "$out" "stub-sha:fresh"; check "comma only in a symlink name: accepted, the physical path is what is used" $?

run pf-normal tgt2 -- --print-flags
[ "$rc" -eq 0 ] && has "$out" "RUSTFLAGS=--remap-path-prefix=" && has "$out" "-Wl,-oso_prefix,$work/t-pf-normal/tgt2" && ! has "$log" cargo-invoked; check "--print-flags, normal path: prints the flags incl. oso_prefix, cargo not invoked" $?
run pf-comma "a,b" -- --print-flags
obs "--print-flags with a comma target"
refused; check "--print-flags, comma path: refused (exit 2), prints no flags" $?

run linux-comma "a,b" STUB_UNAME=Linux --
obs "comma target on non-Darwin"
[ "$rc" -eq 0 ] && has "$out" "stub-sha:fresh" && has "$log" "no_wl_arg"; check "non-Darwin, comma path: unchanged (no -Wl argument is passed, so no guard)" $?
run linux-pf "a,b" STUB_UNAME=Linux -- --print-flags
[ "$rc" -eq 0 ] && has "$out" "RUSTFLAGS=--remap-path-prefix=" && ! has "$out" "oso_prefix"; check "non-Darwin, --print-flags with a comma path: unchanged" $?

mkdir -p "$work/t-home/h,x"
run cargohome tgt3 CARGO_HOME="$work/t-home/h,x" --
[ "$rc" -eq 0 ] && has "$log" "prefix_intact=yes"; check "comma in CARGO_HOME only (remap flag, not the linker prefix): accepted" $?

run space "a b" --
[ "$rc" -eq 2 ] && has "$err" "whitespace" && ! has "$log" cargo-invoked; check "existing whitespace guard still refuses (exit 2)" $?

echo "summary: pass=$pass fail=$fail (stubbed tools, modelled linker splitting, synthetic tree $work)"
[ "$fail" -eq 0 ]
