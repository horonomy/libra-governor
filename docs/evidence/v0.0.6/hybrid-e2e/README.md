# Libra v0.0.6 hybrid end-to-end evidence (HORO-2936)

Real (no mocks) run of the hybrid dashboard: two private control-plane deployments of one image,
each with a real, non-synthetic tenant account and a real Governor enrolled over TLS (the task
data itself comes from synthetic hook sessions, see Workload), plus the local
dashboard of the self-host Governor, all driven by one Chromium (159.0.8154.6, Playwright 1.65.1)
at 1280x800, 820x1180 and 390x844 (light and dark). Everything is local-equivalent evidence; hosted CI is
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
no spend). Both control planes received 6 task records, schema `libra.sync.task-record/0.2`
(the outage check later runs 4 more self-host sessions, so the self-host tenant ends at 10; the
isolation check runs before it).

## Result
- 114 screenshots (console: overview, forecast, exceptions, budget, policies, tasks, task
  detail for two deployments; local: budget, tasks, metrics, sync, task detail), light and dark at
  three viewports, 0 console errors or CSP violations, 0 serious or critical Axe violations
  (axe-core 4.14.1, every captured page at every captured viewport and scheme: the
  manifest lists the 114 scans).
- Parity, as text-presence checks on the rendered task detail at 1280x800 (not a full visual
  comparison), every configuration: replan section, admission section, "The admission limit is
  cooperative" wording, unknown rendered as unknown, never the word "bill", no hard-cap claim. The
  consoles also show the "never sent to the control plane" privacy sentence; the local dashboard
  has no such per-task sentence, so its read-only footer is checked instead (its "never synced"
  list is on the Sync page).
- The first run of this harness found a real defect: the local dashboard violated its own CSP
  (`script-src` `eval`, zod JIT). Fixed in libra-governor #371 (HORO-2903); this evidence is from
  the fixed Governor (binary sha256 in the manifest).
- The image build also found two defects (Node 22.12.0 could not run pnpm 11; the bundled corepack
  failed signature verification), fixed in libra-control-plane #24.

## Live cross-tenant isolation (positive and negative, real API over TLS)
`live_isolation` in the manifest: 23 checks per deployment (self-host 23/23, managed-equivalent
23/23). A second real tenant B sits beside tenant A in each deployment. Positive: each tenant lists
its own tasks and installations (tenant A by count and membership, tenant B by the exact set
of ingested task ids) and reads its own task, installation and policy
fingerprints (HTTP 200). Negative: reading the other tenant's task or installation is 404 and
indistinguishable from a missing id (no existence oracle); anonymous, forged-cookie and bearer
requests are 401; tenant A's credential writing a record for tenant B's installation is exactly
403 and leaves B's task count unchanged. Also: tenant B lists exactly the task ids ingested for it; anonymous access is refused on every
tenant-scoped read route; budget and policy views never mention the other tenant; the no-oracle
check compares status, body and content/cache headers. Credentials stay in memory and never reach
the record.

## Control-plane outage (local authority)
`live_outage` in the manifest: the self-host control plane is stopped while its enrolled Governor
keeps handling real hooks. Hook exit codes equal the pre-outage baseline, the preflight ran (not skipped) within a latency
budget, and the preflight headline and draft completion contract text are identical (ids, timings
and the history-dependent estimate line are not compared). A blocking or deny decision during the
outage is NOT exercised (no shared budget or denying policy is configured). Sync stays `active` with rows pending and no gap, and after
the control plane is restarted the backlog is delivered (control-plane tasks 6 -> 10).

## Local dashboard states (SYNTHETIC ledger fixtures, not real-provider evidence)
`local_dashboard_states` in the manifest and `screenshots/states/`: the real `libra-governor
dashboard` over ledgers built by the test-only generator (`docs/design/local-dashboard-state-
fixtures.md`), six sets at 1280x800, 820x1180 and 390x844 (165 screenshots: light and dark at three viewports (dark: navigation views and the first task);
axe on every page:
0 serious/critical, 0 console problems):

| Set | What it shows |
|---|---|
| full | 10 tasks: admit, deny, approval required, unknown and not-evaluated verdicts; overrun classes (none, avoidable, unclassified, not evaluable); replan counts 0, 2, 3 and "unknown"; outcome provenance from the Governor, from an outcome provider, unattested ("No authoritative attestation"), and conflicting ("Attestations disagree, so the outcome is shown as unknown"); a task that ran despite a cooperative deny |
| stale | only old activity; freshness reads "Freshness not reported" |
| empty | a ledger with no tasks |
| missing | no ledger file: "No tasks recorded yet" |
| corrupt | an unreadable ledger: red "Unavailable" card (wording is imprecise: says the schema is not current, tracked in HORO-2944) |
| offline | server stopped after load: the page says the dashboard server is unreachable and shows no rows (all three viewports; light only, no dark variant) |

## Not verified (see `not_verified` in the manifest)
Real-provider behaviour (all workloads and fixtures are synthetic: no provider calls, no spend);
console rendering of deny, replans, overruns and known amounts (the console workload has unknown
amounts; those states are exercised only by the local-dashboard fixtures, which prove rendering and
not that a daemon produced them; the outcome source "this Governor" has no production writer in
v0.0.6); retention enforcement in a live deployment (scheduled, not run here); loop detection (Governor
0.0.6 does not set the `loop_detected` flag; the console shows it as none reported, and the
possible-tool-loop replan trigger is the loop signal it records; mapping loops to the overrun
class awaits a founder decision);
the `stale` view state (no backend path produces it in this build, only the component renders it);
ledger freshness (not reported by the daemon); macOS peer-UID semantics of the two-principal
harness (it ran in a Linux container: T01, T02, T10a, T11b pass); hosted CI for the control plane;
other browsers; any cloud or production deployment;
real-operator digest re-approval.

## Field-set digest for operator re-approval
`c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d` (schema 0.2, Governor `494def0`;
unchanged from `2f17301`). Operators must run `libra-governor sync preview --json` and
`sync approve --expect <digest>` themselves. This run's approvals were on test installations only.

Console screenshots are stored by sha256 in the private `libra-control-plane` repository
(`docs/evidence/hybrid-e2e/`); local-dashboard screenshots are in `screenshots/local/` here.
Reproduce: `scripts/hybrid_e2e/run.py` (`up`, `seed`, `shots`, `isolation`, `outage`, `manifest`, `down`) and
`scripts/hybrid_e2e/states_run.py` in that repository.
