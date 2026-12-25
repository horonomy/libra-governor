#!/bin/sh
# Build the libra-governor CLI so the binary does not depend on where it was
# built (HORO-2824).
#
# Usage: repro-build.sh [--print-flags] [target-dir]   (--print-flags must come first)
#
# Measured on macOS arm64 (rustc 1.99.1, ld-1267): the Mach-O LC_UUID, and with
# it the ad-hoc signature hash, changes with the *length* of the cargo target
# directory path, because the linker hashes the object paths. Source path, wall
# clock and file mtimes did not matter. `-Wl,-oso_prefix,<target-dir>` strips
# that prefix, so one source revision builds to one binary at any target path.
# Source and cargo-home prefixes are remapped as well. See
# docs/reproducible-build.md for the evidence.
set -eu

# An inherited CDPATH makes `cd` search it first for a relative operand that does not start with ./
# or ../ (the `scripts/..` of a relative invocation, a relative target-dir argument), so a same-named
# directory elsewhere could be entered instead of the caller's, and the shell then prints the new
# path into the `$(cd ... && pwd -P)` captures below. The recipe's directories are always the
# caller-cwd-relative ones, so it ignores the variable.
unset CDPATH

print_flags=0
if [ "${1:-}" = "--print-flags" ]; then
  print_flags=1
  shift
fi

# Inherited cargo environment that would make this recipe report something it did not
# build (HORO-2824). Refuse instead of guessing; a variable that is set but empty counts,
# because cargo reads an empty CARGO_ENCODED_RUSTFLAGS as "no flags" and it still wins.
# - CARGO_BUILD_TARGET: cargo writes to <target-dir>/<triple>/release, but the hash below
#   always reads <target-dir>/release, so an older host binary there could be reported.
# - CARGO_ENCODED_RUSTFLAGS: cargo prefers it to RUSTFLAGS, which silently replaces the
#   recipe flags (and with them the measured binary).
for var in CARGO_BUILD_TARGET CARGO_ENCODED_RUSTFLAGS; do
  if eval "[ \"\${$var+set}\" = set ]"; then
    echo "repro-build: $var is set in the environment; unset it and rerun (the recipe pins the host triple and its own RUSTFLAGS)" >&2
    exit 2
  fi
done

# physical <dir>: set $phys to the exact physical path of <dir>. `$(cd DIR && pwd -P)` would
# strip trailing newlines, so a real directory whose name ends in a newline would silently
# become a different sibling directory; the sentinel keeps the name intact so the whitespace
# check below sees it. A failing cd ends the script as before.
nl='
'
physical() {
  if [ "${2:-}" = -P ]; then
    # `cd -P` walks the filesystem one component at a time, the way mkdir -p and cargo do. Plain `cd`
    # resolves `link/..` lexically (to link's parent as written), so for a symlink `link` the target
    # `link/../out` could name a different directory than the one mkdir -p just created.
    phys=$(cd -P -- "$1" && pwd -P && echo x) || return
  else
    phys=$(cd -- "$1" && pwd -P && echo x) || return
  fi
  phys=${phys%x}
  phys=${phys%"$nl"}
}

physical "$(dirname "$0")/.."
root=$phys
target="${1:-${CARGO_TARGET_DIR:-$root/target}}"
mkdir -p "$target"
physical "$target" -P
target=$phys

cargo_home="${CARGO_HOME:-${HOME:?set HOME or CARGO_HOME}/.cargo}"

# Cargo splits RUSTFLAGS on whitespace, so a path with spaces would corrupt the flags.
case "$root$target$cargo_home" in
  *[[:space:]]*) echo "repro-build: paths must not contain whitespace" >&2; exit 2 ;;
esac

# The macOS linker prefix below is passed as `-Wl,-oso_prefix,<target-dir>`, and the compiler
# driver splits a -Wl argument at every comma, so a comma in the (physical) target directory
# would reach the linker as a different, shorter prefix. Refuse it where the prefix is used;
# `--print-flags` is covered too because it comes after this check. $root and $cargo_home only
# appear in --remap-path-prefix, not in a -Wl argument, so they are not restricted here.
if [ "$(uname -s)" = "Darwin" ]; then
  case "$target" in
    *,*) echo "repro-build: the target directory must not contain a comma (the macOS linker prefix is passed as -Wl,... and split at commas): $target" >&2; exit 2 ;;
  esac
fi

flags="--remap-path-prefix=$root=/src --remap-path-prefix=$cargo_home=/cargo"
if [ "$(uname -s)" = "Darwin" ]; then
  flags="$flags -C link-arg=-Wl,-oso_prefix,$target"
fi

if [ "$print_flags" = 1 ]; then
  echo "CARGO_TARGET_DIR=$target"
  echo "RUSTFLAGS=$flags"
  exit 0
fi

# RUSTFLAGS is replaced, not appended: a caller's own flags would change the
# binary and defeat the purpose of a pinned recipe.
cd "$root"
# Cargo's JSON stream goes to stdout (captured here) and its rendered diagnostics stay on
# stderr; a failing build exits this script with cargo's own status before anything is hashed.
messages=$(CARGO_TARGET_DIR="$target" RUSTFLAGS="$flags" \
  cargo build --release --locked --package libra-governor-cli --bin libra-governor \
    --message-format=json-render-diagnostics)

# Report only the executable cargo says it produced for this bin. A triple chosen by a cargo
# config file (build.target) puts it under <target>/<triple>/release, where the fixed path
# below would instead hold an older host binary. Anything but exactly one matching artifact
# at the expected path fails closed. `fresh` is not consulted: a cached artifact is the same
# file. Cargo emits compact one-line JSON; an escaped path cannot be parsed here, so it is
# rejected rather than guessed.
bin="$target/release/libra-governor"
finished=$(printf '%s\n' "$messages" | grep -cF '"reason":"build-finished","success":true' || true)
artifacts=$(printf '%s\n' "$messages" | grep -F '"reason":"compiler-artifact"' |
  grep -F '"kind":["bin"]' | grep -F '"name":"libra-governor"' | grep -F '/crates/cli/Cargo.toml"' || true)
count=$(printf '%s\n' "$artifacts" | grep -c . || true)
if [ "$finished" != 1 ] || [ "$count" != 1 ]; then
  echo "repro-build: expected one successful build and one compiler-artifact for the libra-governor bin, saw finished=$finished artifacts=$count" >&2
  exit 3
fi
reported=$(printf '%s\n' "$artifacts" | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')
case "$reported" in
  "" | *\\*) echo "repro-build: no usable executable path in the compiler-artifact message" >&2; exit 3 ;;
esac
reported_dir=$(cd "$(dirname "$reported")" 2>/dev/null && pwd -P) || reported_dir=
if [ "$reported_dir/$(basename "$reported")" != "$bin" ] || [ ! -f "$bin" ]; then
  echo "repro-build: cargo reports the executable at $reported, not $bin; refusing to hash a different file (a config-selected build.target?)" >&2
  exit 3
fi

# On macOS the LC_UUID is part of the measured result, so it is read before anything is
# printed. A failing otool (even after partial output) ends the script with otool's own exit
# status. Otherwise the output must contain exactly one LC_UUID command with exactly one
# `uuid <value>` line (no second uuid line, no extra field) whose value has the 8-4-4-4-12 hex
# form; a missing, empty, repeated or malformed one exits 3 instead of printing a hash with a
# missing or unrelated uuid. Output order and format are unchanged.
if [ "$(uname -s)" = "Darwin" ]; then
  load_commands=$(otool -l "$bin")
  uuids=$(printf '%s\n' "$load_commands" | awk '
    function flush() { if (in_uuid) print (lines == 1 && !malformed ? value : "-") }
    $1 == "cmd" { flush(); in_uuid = ($2 == "LC_UUID"); lines = 0; malformed = 0; value = ""; next }
    in_uuid && $1 == "uuid" { lines++; value = $2; if (NF != 2) malformed = 1 }
    END { flush() }')
  if [ "$(printf '%s\n' "$uuids" | grep -c .)" != 1 ] ||
    ! printf '%s\n' "$uuids" | grep -Eq '^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$'; then
    echo "repro-build: expected exactly one well-formed LC_UUID in 'otool -l $bin'" >&2
    exit 3
  fi
fi

shasum -a 256 "$bin"
if [ "$(uname -s)" = "Darwin" ]; then
  echo "uuid $uuids"
fi
