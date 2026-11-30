# Libra web workspace

Public web workspace for Libra v0.0.6 (HORO-2822, epic HORO-2820). Contract: `docs/adr/0028-local-dashboard-and-metadata-sync.md` and `docs/api/libra-local-dashboard-v1.yaml`.

- `packages/ui` (`@libra/ui`, Apache-2.0): design tokens, Radix-based primitives, `Money`, `BasisBadge`, guarantee and coverage labels, charts, state components.
- `apps/local-dashboard`: Vite + React + TypeScript SPA. It reads only the local dashboard API and never recomputes economics.

Built bundles are not committed here; integrating them into `crates/local-ui` is a separate lane.

## Commands (run in `web/`)

| Command | What it does |
|---|---|
| `pnpm install --frozen-lockfile` | Install the pinned toolchain |
| `pnpm typecheck` | `tsc --noEmit`, strict |
| `pnpm lint` | ESLint (typescript-eslint, react-hooks, jsx-a11y) |
| `pnpm test` | Vitest + Testing Library + MSW + axe |
| `pnpm build` | Typecheck then `vite build` |
| `pnpm bundle:size` | Gzip size of `dist/`, fails over 250 KB (ADR-0028 D3) |
| `pnpm openapi:generate` / `pnpm openapi:check` | Regenerate / drift-check `src/api/generated/schema.d.ts` from the OpenAPI file |
| `pnpm e2e` | Playwright against `vite preview` at phone, tablet and desktop (light), plus phone and desktop in the dark colour scheme for Budget and Metrics; baselines in `apps/local-dashboard/e2e/screenshots`. Update intended changes with `pnpm e2e --update-snapshots` |
| `pnpm --filter @libra/local-dashboard dev:mock` | Dev server with MSW; all data is labelled SYNTHETIC |

Playwright serves SYNTHETIC fixtures through route interception, so the production bundle is tested unchanged.

## Pinned versions

Node 23.11.0 (`.nvmrc`), pnpm 11.13.0. All dependencies are exact versions; `pnpm-lock.yaml` is committed.
TypeScript is pinned to 6.0.3 through a workspace override because typescript-eslint and openapi-typescript do not support TypeScript 7.

typescript 6.0.3, vite 8.4.0, vitest 5.1.2, react 19.3.1, react-router 8.5.3, @tanstack/react-query 5.108.4, zod 4.6.7, msw 3.0.8, openapi-typescript 7.13.0, @playwright/test 1.65.1, @axe-core/playwright 4.14.1, eslint 10.16.0, typescript-eslint 8.74.0, @radix-ui/react-tooltip 1.4.1, @radix-ui/react-progress 1.2.1, @radix-ui/react-visually-hidden 1.2.13, jsdom 31.0.1, @testing-library/react 16.3.3.
