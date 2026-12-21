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

print_flags=0
if [ "${1:-}" = "--print-flags" ]; then
  print_flags=1
  shift
fi

root=$(cd "$(dirname "$0")/.." && pwd -P)
target="${1:-${CARGO_TARGET_DIR:-$root/target}}"
mkdir -p "$target"
target=$(cd "$target" && pwd -P)

cargo_home="${CARGO_HOME:-${HOME:?set HOME or CARGO_HOME}/.cargo}"

# Cargo splits RUSTFLAGS on whitespace, so a path with spaces would corrupt the flags.
case "$root$target$cargo_home" in
  *[[:space:]]*) echo "repro-build: paths must not contain whitespace" >&2; exit 2 ;;
esac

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
CARGO_TARGET_DIR="$target" RUSTFLAGS="$flags" \
  cargo build --release --locked --package libra-governor-cli --bin libra-governor

bin="$target/release/libra-governor"
shasum -a 256 "$bin"
if [ "$(uname -s)" = "Darwin" ]; then
  otool -l "$bin" | awk '/LC_UUID/{f=1} f&&/uuid/{print "uuid " $2; exit}'
fi
