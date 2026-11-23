#!/bin/sh
# Fictional corporate-budget connector used ONLY by tests/corporate_budget_cli.rs.
# Absolute paths only: the runner clears PATH before exec.
#
#   argv[1] = directory holding describe.json and balance.json (the frame
#             replayed for that op; a missing file makes the connector fail),
#   argv[2] = capture file: every request frame is appended, so a test can
#             prove which ops were sent.
set -u
dir="$1"
capture="${2:-}"
request="$(/bin/cat)"
if [ -n "$capture" ]; then
  printf '%s\n' "$request" >>"$capture"
fi
# A test can hold the connector here by creating "$dir/gate" and release it by
# removing the file.
while [ -e "$dir/gate" ]; do
  /bin/sleep 0.05
done
case "$request" in
  *'"op":"describe"'*) exec /bin/cat "$dir/describe.json" ;;
  *'"op":"balance"'*) exec /bin/cat "$dir/balance.json" ;;
  *) exit 98 ;;
esac
