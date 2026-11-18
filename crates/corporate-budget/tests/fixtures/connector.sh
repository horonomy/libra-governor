#!/bin/sh
# Fictional corporate-budget connector used ONLY by tests/client_process.rs.
# Absolute paths only: run_one_shot clears PATH before exec.
#
#   argv[1] = mode, argv[2] = response template (one JSON line),
#   argv[3] = capture path: the request frame read from stdin is written
#             here, so a test can prove whether the connector was spawned.
set -u
mode="$1"
template="$2"
capture="${3:-}"

request="$(/bin/cat)"
if [ -n "$capture" ]; then
  printf '%s' "$request" >"$capture"
fi

case "$mode" in
  ok)
    /bin/cat "$template"
    exit 0
    ;;
  hang)
    exec /bin/sleep 30
    ;;
  crash)
    exit 3
    ;;
  crash_after_frame)
    /bin/cat "$template"
    exit 7
    ;;
  extra_output)
    /bin/cat "$template"
    /bin/cat "$template"
    exit 0
    ;;
  garbage)
    printf '%s\n' 'not a json frame'
    exit 0
    ;;
  oversized)
    /usr/bin/head -c 70000 /dev/zero | /usr/bin/tr '\0' 'a'
    exit 0
    ;;
  *)
    exit 99
    ;;
esac
