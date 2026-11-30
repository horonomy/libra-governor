#!/bin/bash
# One admitted job: install, generate, then every check, logging command, exit code and output.
# Usage (from anywhere): LOG=<file> bash web/scripts/run-all.sh
cd "$(dirname "$0")/.." || exit 64
LOG="${LOG:-/private/tmp/claude-501/libra-web-c1.log}"
: > "$LOG"
step() {
  local name="$1"; shift
  echo "=== STEP $name :: $*" | tee -a "$LOG"
  "$@" 2>&1 | tee -a "$LOG"
  local rc=${PIPESTATUS[0]}
  echo "=== EXIT $name $rc" | tee -a "$LOG"
}
step add-root pnpm add -w -D typescript eslint @eslint/js typescript-eslint eslint-plugin-react-hooks eslint-plugin-jsx-a11y globals
step add-ui pnpm --filter @libra/ui add react react-dom @radix-ui/react-tooltip @radix-ui/react-progress @radix-ui/react-visually-hidden
step add-ui-dev pnpm --filter @libra/ui add -D @types/react @types/react-dom @types/node vitest jsdom @testing-library/react @testing-library/jest-dom vitest-axe
step add-app pnpm --filter @libra/local-dashboard add react react-dom react-router @tanstack/react-query zod "@libra/ui@workspace:*"
step add-app-dev pnpm --filter @libra/local-dashboard add -D @types/react @types/react-dom @types/node vite @vitejs/plugin-react vitest jsdom msw openapi-typescript @playwright/test @axe-core/playwright @testing-library/react @testing-library/jest-dom vitest-axe
step openapi-generate pnpm openapi:generate
step msw-init pnpm --filter @libra/local-dashboard exec msw init mock-public --no-save
step typecheck pnpm typecheck
step lint pnpm lint
step test pnpm test
step build pnpm build
step bundle-size pnpm bundle:size
step openapi-check pnpm openapi:check
step playwright-install pnpm --filter @libra/local-dashboard exec playwright install chromium
step e2e pnpm --filter @libra/local-dashboard exec playwright test --update-snapshots
step versions pnpm list -r --depth 0
echo "=== ALL DONE" | tee -a "$LOG"
