#!/bin/sh
# Enterprise golden journey driver (HORO-2570 P11).
# usage: run_journey.sh <libra-governor binary> <results.json>
# Records the binary's sha256 before and after; the journey also re-hashes it around every scenario.
set -u
BIN=${1:?usage: run_journey.sh <libra-governor binary> <results.json>}
OUT=${2:?usage: run_journey.sh <libra-governor binary> <results.json>}
HERE=$(cd "$(dirname "$0")" && pwd)
[ -x "$BIN" ] || { echo "binary not executable: $BIN" >&2; exit 2; }
command -v python3 >/dev/null || { echo "python3 is required" >&2; exit 2; }
SHA_START=$(shasum -a 256 "$BIN" | cut -d' ' -f1)
echo "binary=$BIN sha256_start=$SHA_START"
python3 -B "$HERE/journey.py" --binary "$BIN" --out "$OUT"
RC=$?
SHA_END=$(shasum -a 256 "$BIN" | cut -d' ' -f1)
echo "sha256_end=$SHA_END same_binary=$([ "$SHA_START" = "$SHA_END" ] && echo yes || echo NO) journey_exit=$RC"
[ "$SHA_START" = "$SHA_END" ] || exit 3
exit $RC
