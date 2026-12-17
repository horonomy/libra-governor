# Libra v0.0.6 hybrid end-to-end evidence (HORO-2936)

Real (no mocks) run of the hybrid dashboard: two private control-plane deployments of one image,
each with a real, non-synthetic tenant account and a real Governor enrolled over TLS (the task
data itself comes from synthetic hook sessions, see Workload), plus the local
dashboard of the self-host Governor, all driven by one Chromium (159.0.8154.6, Playwright 1.65.1)
at 1280x800, 820x1180 and 390x844 (light). Everything is local-equivalent evidence; hosted CI is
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
- 57 screenshots (console: overview, forecast, exceptions, budget, policies, tasks, task detail for
  two deployments; local: budget, tasks, metrics, sync, task detail), 0 console errors or CSP
  violations, 0 serious or critical Axe violations (axe-core 4.14.1, 1280x800 only; the manifest
  lists the 19 pages scanned).
- Parity, as text-presence checks on the rendered task detail at 1280x800 (not a full visual
  comparison), every configuration: replan section, admission section, "The admission limit is
  cooperative" wording, unknown rendered as unknown, never the word "bill", no hard-cap claim. The
  consoles also show the "never sent to the control plane" privacy sentence; the local dashboard
  has no such per-task sentence, so its read-only footer is checked instead (its "never synced"
  list is on the Sync page).
- The first run of this harness found a real defect: the local dashboard violated its own CSP
  (`script-src` `eval`, zod JIT). Fixed in libra-governor #371 (HORO-2903); this evidence is from
  the fixed Governor (`95d7a9d`, binary sha256 in the manifest).
- The image build also found two defects (Node 22.12.0 could not run pnpm 11; the bundled corepack
  failed signature verification), fixed in the control-plane PR that carries this harness.

## Live cross-tenant isolation (positive and negative, real API over TLS)
`live_isolation` in the manifest: 20 checks per deployment (self-host 20/20, managed-equivalent
20/20). A second real tenant B sits beside tenant A in each deployment. Positive: each tenant lists
exactly its own tasks and installations and reads its own task, installation and policy
fingerprints (HTTP 200). Negative: reading the other tenant's task or installation is 404 and
indistinguishable from a missing id (no existence oracle); anonymous, forged-cookie and bearer
requests are 401; tenant A's credential writing a record for tenant B's installation is exactly
403 and leaves B's task count unchanged. Credentials stay in memory and never reach the record.

## Local dashboard states (SYNTHETIC ledger fixtures, not real-provider evidence)
`local_dashboard_states` in the manifest and `screenshots/states/`: the real `libra-governor
dashboard` over ledgers built by the test-only generator (`docs/design/local-dashboard-state-
fixtures.md`), six sets at 1280x800, 820x1180 and 390x844 (99 screenshots, axe at 1280x800: 0
serious/critical, 0 console problems):

| Set | What it shows |
|---|---|
| full | 10 tasks: admit, deny, approval required, unknown and not-evaluated verdicts; overrun classes (none, avoidable, unclassified, not evaluable); replan counts 0, 2, 3 and "unknown"; outcome provenance from the Governor, from an outcome provider, unattested ("No authoritative attestation"), and conflicting ("Attestations disagree, so the outcome is shown as unknown"); a task that ran despite a cooperative deny |
| stale | only old activity; freshness reads "Freshness not reported" |
| empty | a ledger with no tasks |
| missing | no ledger file: "No tasks recorded yet" |
| corrupt | an unreadable ledger: red "Unavailable" card (wording is imprecise: says the schema is not current, tracked in HORO-2944) |
| offline | server stopped after load: the page says the dashboard server is unreachable and shows no rows (all three viewports) |

## Not verified (see `not_verified` in the manifest)
Real-provider behaviour (all workloads and fixtures are synthetic: no provider calls, no spend);
the `stale` view state (no backend path produces it in this build, only the component renders it);
ledger freshness (not reported by the daemon); macOS peer-UID semantics of the two-principal
harness (it ran in a Linux container: T01, T02, T10a, T11b pass); hosted CI for the control plane;
dark theme and other browsers for the local dashboard; any cloud or production deployment;
real-operator digest re-approval.

## Field-set digest for operator re-approval
`c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d` (schema 0.2, Governor `95d7a9d`;
unchanged from `2f17301`). Operators must run `libra-governor sync preview --json` and
`sync approve --expect <digest>` themselves. This run's approvals were on test installations only.

Console screenshots are stored by sha256 in the private `libra-control-plane` repository
(`docs/evidence/hybrid-e2e/`); local-dashboard screenshots are in `screenshots/local/` here.
Reproduce: `scripts/hybrid_e2e/run.py` (`up`, `seed`, `shots`, `isolation`, `manifest`, `down`) and
`scripts/hybrid_e2e/states_run.py` in that repository.
