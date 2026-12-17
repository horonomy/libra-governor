# Libra v0.0.6 hybrid end-to-end evidence (HORO-2936)

Real (no mocks) run of the hybrid dashboard: two private control-plane deployments of one image,
each with a real, non-synthetic tenant account and a real Governor enrolled over TLS (the task
data itself comes from synthetic hook sessions, see Workload), plus the local
dashboard of the self-host Governor, all driven by one Chromium (159.0.8154.6, Playwright 1.65.1)
at 1280x800, 820x1180 and 390x844 (light) and 1280x800 and 390x844 (dark). Everything is local-equivalent evidence; hosted CI is
unavailable for the `horonomy` organization and this is not a hosted-CI pass.

`manifest.json` is the record: tested SHAs, Governor binary sha256, image id (identical for both
configurations), CA/leaf fingerprints, installation ids, the field-set digest, row counts, per-
screenshot sha256, parity checks, the Axe result and the NOT_VERIFIED list.

## What ran
| Configuration | How |
|---|---|
| Local | `libra-governor dashboard` of the self-host Governor (loopback, per-run token) |
| Self-host | `docker compose` (`docker-compose.yml`), project `libra-e2e-selfhost` |
| Managed-equivalent | `docker-compose.yml` + `docker-compose.managed-equivalent.yml`, project `libra-e2e-managed` (same image id) |

A test-only CA and a TLS terminator bound to one RFC1918 LAN address (never `0.0.0.0`) front both
deployments. The Governors trust the CA through `sync enroll --ca-file`; Chromium trusts the leaf by
SPKI pin. The keychain and `/etc/hosts` are untouched; keys never leave the scratch directory.
Each Governor was enrolled with a credential piped from `libra-cp installation create`, previewed
(`sync preview --json`), and approved with `sync approve --expect <digest>` before any workload.
Workload: 6 synthetic sessions per Governor through the real Claude Code hooks (no provider calls,
no spend). Both control planes received 6 task records, schema `libra.sync.task-record/0.2`.

## Result
- 95 screenshots (console: overview, forecast, exceptions, budget, policies, tasks, task
  detail for two deployments; local: budget, tasks, metrics, sync, task detail), light at three
  viewports and dark at two, 0 console errors or CSP violations, 0 serious or critical Axe
  violations (axe-core 4.14.1, every captured page at every captured viewport and scheme: the manifest
  lists the 95 scans).
- Parity, as text-presence checks on the rendered task detail at 1280x800 (not a full visual
  comparison), every configuration: replan section, admission section, "The admission limit is
  cooperative" wording, unknown rendered as unknown, never the word "bill", no hard-cap claim. The
  consoles also show the "never sent to the control plane" privacy sentence; the local dashboard
  has no such per-task sentence, so its read-only footer is checked instead (its "never synced"
  list is on the Sync page).
- The first run of this harness found a real defect: the local dashboard violated its own CSP
  (`script-src` `eval`, zod JIT). Fixed in libra-governor #371 (HORO-2903); this evidence is from
  the fixed Governor (`b61bd7a`).
- The image build also found two defects (Node 22.12.0 could not run pnpm 11; the bundled corepack
  failed signature verification), fixed in the control-plane PR that carries this harness.

## Not verified (see `not_verified` in the manifest)
Amounts, replan counts above zero and deny/approval_required verdicts (the no-provider workload
cannot produce them; views show unknown/zero as recorded); hosted CI; dark theme and other
browsers; any cloud or production deployment; real-operator digest re-approval; cross-tenant
isolation in the live run.

## Field-set digest for operator re-approval
`c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d` (schema 0.2, Governor `b61bd7a`;
unchanged from `2f17301`). Operators must run `libra-governor sync preview --json` and
`sync approve --expect <digest>` themselves. This run's approvals were on test installations only.

Console screenshots are stored by sha256 in the private `libra-control-plane` repository
(`docs/evidence/hybrid-e2e/`); local-dashboard screenshots are in `screenshots/local/` here.
Reproduce: `scripts/hybrid_e2e/run.py` (`up`, `seed`, `shots`, `manifest`, `down`) in that repository.
