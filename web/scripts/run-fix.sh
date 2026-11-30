#!/bin/bash
# Fix-cycle job: pin TypeScript 6 (typescript-eslint and openapi-typescript do not support 7), then run every check.
cd "$(dirname "$0")/.." || exit 64
LOG="${LOG:-/private/tmp/claude-501/libra-web-c1-fix.log}"
: > "$LOG"
step() {
  local name="$1"; shift
  echo "=== STEP $name :: $*" | tee -a "$LOG"
  "$@" 2>&1 | tee -a "$LOG"
  local rc=${PIPESTATUS[0]}
  echo "=== EXIT $name $rc" | tee -a "$LOG"
}
step install-exact pnpm install --no-frozen-lockfile
step pin-typescript pnpm add -w -D -E typescript@6.0.3
step openapi-generate pnpm openapi:generate
step typecheck pnpm typecheck
step lint pnpm lint
step test pnpm test
step build pnpm build
step bundle-size pnpm bundle:size
step openapi-check pnpm openapi:check
step e2e pnpm --filter @libra/local-dashboard exec playwright test
step versions pnpm list -r --depth 0
echo "=== ALL DONE" | tee -a "$LOG"
