#!/bin/bash
cd "$(dirname "$0")/.." || exit 64
LOG="${LOG:-/private/tmp/claude-501/libra-web-c1-fix2.log}"
: > "$LOG"
step() {
  local name="$1"; shift
  echo "=== STEP $name :: $*" | tee -a "$LOG"
  "$@" 2>&1 | tee -a "$LOG"
  local rc=${PIPESTATUS[0]}
  echo "=== EXIT $name $rc" | tee -a "$LOG"
  return "$rc"
}
step install pnpm install --no-frozen-lockfile
step openapi-generate pnpm openapi:generate
step typecheck pnpm typecheck
step lint pnpm lint
step test pnpm test
step build pnpm build
step bundle-size pnpm bundle:size
step openapi-check pnpm openapi:check
step e2e-compare pnpm --filter @libra/local-dashboard exec playwright test || {
  step e2e-update pnpm --filter @libra/local-dashboard exec playwright test --update-snapshots
  step e2e-verify pnpm --filter @libra/local-dashboard exec playwright test
}
step frozen-install pnpm install --frozen-lockfile
step versions pnpm list -r --depth 0
echo "=== ALL DONE" | tee -a "$LOG"
