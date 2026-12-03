#!/usr/bin/env bash
# Black-box smoke test of `libra-governor dashboard` over a real loopback
# socket (HORO-2822, ADR-0028 D2). Lives outside crates/*/tests on purpose: the
# egress guard bans socket dials and `curl` subprocesses in scanned Rust
# sources, and is not relaxed for this check.
#
#   LIBRA_BIN=target/debug/libra-governor scripts/dashboard-smoke.sh
#
# Runs against an empty temporary state directory (no real ledger or config).
# The per-run token is never printed: it is kept in 0600 files and passed to
# curl/grep by file, and the script fails if it appears in any response.
set -u

BIN="${LIBRA_BIN:?set LIBRA_BIN to the libra-governor binary}"
WORK="$(mktemp -d)"
FAILS=0
CHECKS=0
PID=""

cleanup() {
  if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then kill -INT "$PID" 2>/dev/null; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

check() { # name expected actual
  CHECKS=$((CHECKS + 1))
  if [ "$2" = "$3" ]; then echo "ok   $1 ($3)"; else echo "FAIL $1: expected $2 got $3"; FAILS=$((FAILS + 1)); fi
}

mkdir -p "$WORK/state" "$WORK/out"
chmod 700 "$WORK"
export LIBRA_GOVERNOR_STATE_DIR="$WORK/state" HOME="$WORK/home"
mkdir -p "$HOME"

"$BIN" dashboard >"$WORK/stdout" 2>"$WORK/stderr" &
PID=$!

URL=""
for _ in $(seq 1 100); do
  URL="$(grep -m1 '^http://127\.0\.0\.1:[0-9]*/#t=' "$WORK/stdout" 2>/dev/null || true)"
  [ -n "$URL" ] && break
  kill -0 "$PID" 2>/dev/null || break
  sleep 0.1
done
if [ -z "$URL" ]; then echo "FAIL: no launch URL printed"; exit 1; fi

HOSTPORT="${URL#http://}"; HOSTPORT="${HOSTPORT%%/*}"
PORT="${HOSTPORT##*:}"
(umask 077; printf '%s' "${URL##*#t=}" >"$WORK/token"
 printf 'Authorization: Bearer %s\n' "$(cat "$WORK/token")" >"$WORK/auth")
BASE="http://$HOSTPORT"

code() { # method path [extra curl args...]; prints status, saves body+headers
  local method="$1" path="$2"; shift 2
  curl -s --max-time 5 -X "$method" -D "$WORK/out/h" -o "$WORK/out/b" -w '%{http_code}' "$@" "$BASE$path"
  cat "$WORK/out/h" "$WORK/out/b" >>"$WORK/out/all"
}

check "launch URL has the token only in the fragment" "1" "$(printf '%s' "${URL%%#*}" | grep -cv 't=')"
check "GET / is served without a token" 200 "$(code GET /)"
check "GET /index.html" 200 "$(code GET /index.html)"
check "foreign Host is refused (421)" 421 "$(code GET / -H 'Host: evil.test')"
check "API without token (401)" 401 "$(code GET /api/v1/meta)"
check "API with a wrong token (401)" 401 "$(code GET /api/v1/meta -H 'Authorization: Bearer 0000')"
check "API with the token (200)" 200 "$(code GET /api/v1/meta -H @"$WORK/auth")"
check "meta says read-only" true "$(python3 -I -c 'import json,sys;print(str(json.load(open(sys.argv[1]))["read_only"]).lower())' "$WORK/out/b")"
check "POST is refused (405)" 405 "$(code POST /api/v1/meta -H @"$WORK/auth")"
check "foreign Origin is refused (403)" 403 "$(code GET / -H 'Origin: http://evil.test')"
check "unknown task (404)" 404 "$(code GET /api/v1/tasks/does-not-exist -H @"$WORK/auth")"
for ep in budget tasks metrics sync; do
  check "GET /api/v1/$ep (200)" 200 "$(code GET "/api/v1/$ep" -H @"$WORK/auth")"
done
check "tasks view is empty on an empty state dir" empty "$(code GET /api/v1/tasks -H @"$WORK/auth" >/dev/null; python3 -I -c 'import json,sys;print(json.load(open(sys.argv[1]))["view_state"])' "$WORK/out/b")"
check "bad limit (400)" 400 "$(code GET '/api/v1/tasks?limit=0' -H @"$WORK/auth")"

if grep -qF -f "$WORK/token" "$WORK/out/all"; then LEAK=0; else LEAK=1; fi
check "the token never appears in any response" 1 "$LEAK"

# Connection cap: 32 held connections, the 33rd is closed at once, and the
# server recovers once they are released.
CAP="$(python3 -I - "$PORT" <<'PY'
import socket, sys
port = int(sys.argv[1])
held = []
try:
    for _ in range(32):
        s = socket.create_connection(("127.0.0.1", port), timeout=2)
        held.append(s)
    extra = socket.create_connection(("127.0.0.1", port), timeout=2)
    extra.settimeout(2)
    try:
        data = extra.recv(1)
        print("closed" if data == b"" else "served")
    except socket.timeout:
        print("not_closed")
    except ConnectionResetError:
        print("closed")
    extra.close()
finally:
    for s in held:
        s.close()
PY
)"
check "33rd concurrent connection is closed immediately" closed "$CAP"
sleep 0.5
check "server recovers after the connections are released" 200 "$(code GET /)"

kill -INT "$PID" 2>/dev/null
for _ in $(seq 1 50); do kill -0 "$PID" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$PID" 2>/dev/null; then check "exits on Ctrl-C (SIGINT)" exited running; else
  wait "$PID"; check "exits on Ctrl-C with status 0" 0 "$?"; fi
PID=""
check "stderr names the stop reason" 1 "$(grep -c 'stopped' "$WORK/stderr")"
if grep -qF -f "$WORK/token" "$WORK/stderr"; then check "stderr carries no token" none leaked; fi

echo "dashboard-smoke: $CHECKS checks, $FAILS failed"
[ "$FAILS" -eq 0 ] && echo SMOKE_PASS
exit "$FAILS"
