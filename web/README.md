# Libra web workspace

Public web workspace for Libra v0.0.6 (HORO-2822, epic HORO-2820). Contract: `docs/adr/0028-local-dashboard-and-metadata-sync.md` and `docs/api/libra-local-dashboard-v1.yaml`.

- `packages/ui` (`@libra/ui`, Apache-2.0): design tokens, Radix-based primitives, `Money`, `BasisBadge`, guarantee and coverage labels, charts, state components.
- `apps/local-dashboard`: Vite + React + TypeScript SPA. It reads only the local dashboard API and never recomputes economics.

## Replan and admission sections (`@libra/ui`)

`ReplanSection` and `AdmissionSection` render the sync-0.2 `replan` and `admission` task blocks (ADR-0028 D10) so Local and the control-plane console show identical wording. Both take the block as a prop (`replan?: ReplanBlock | null`, `admission?: AdmissionBlock | null`) and never fetch. The blocks hold integers and closed enums only; the components render no free text, ids or amounts.

| Input | Rendered |
|---|---|
| block absent or `null` (schema 0.1, older Governor) | "not reported by this Governor version" (never 0) |
| `replan.count` / `by_trigger` null, `final_state` `unknown` | "unknown" (never 0) |
| `replan.count` | the number, with "count of automatic replans (not a timeline)" |
| `admission.verdict` `approval_required` | "approval required" and "approval decision: not recorded" (never implies the approval was given) |
| `admission.verdict` `deny` | "ran despite a cooperative deny" (never "blocked") |
| any admission verdict | "Verdict of the task's initial plan only." and a note that the admission limit is cooperative |

The wording strings are exported as `REPLAN_WORDING`, `ADMISSION_WORDING` and `NOT_REPORTED`. Control-plane vendors this kit with `scripts/vendor-ui.sh`.

The built bundle is committed under `crates/local-ui/assets/` and embedded in the binary (ADR-0028 D3); no Node is needed to run the dashboard.

## Embedding the bundle (heavy: pnpm install + vite build)

| Command (repo root) | What it does |
|---|---|
| `python3 scripts/local-ui-assets.py generate` | Builds the app, replaces `crates/local-ui/assets/`, rewrites the digest table `crates/local-ui/src/assets_table.rs`, fails over 250 KB gzip |
| `python3 scripts/local-ui-assets.py check` | Rebuilds into a temporary directory and fails unless the committed files and table match it byte for byte (SHA-256) |

Run both only through the resource-admission queue. Re-run `generate` after any change under `web/` that reaches the bundle (including `pnpm openapi:generate` output), and commit the result with that change.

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
