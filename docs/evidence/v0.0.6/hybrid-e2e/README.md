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
Workload (synthetic sessions through the real Claude Code hooks and the real sync path; no provider
calls, no spend): 6 plain sessions per Governor (amounts unknown), then a rich workload: known token
amounts (a synthetic Claude-Code-shaped transcript read by the Stop hook), a shared monthly budget
configured with `shared-budget init`, policy denials and an approval-required verdict from the
product's own `config.json` policy presets, automatic replans from the daemon's tool-loop detector
(counts 1 and 3) and an overrun (settled far above the admission P90). Nothing writes the ledger
directly. Task records (schema `libra.sync.task-record/0.2`) present in the consoles when the
screenshots were taken: self-host 20, managed-equivalent 17 (the self-host Governor also ran three
policy probes). The outage steps run afterwards and add more.

Governor under test: `437c1e5` (origin/main); the binary sha256 is in the manifest. Control plane:
image built from `42eb809`.

## Result
- 150 screenshots (console: overview, forecast, exceptions, budget, policies, tasks, task
  detail for two deployments; the first task detail at all viewports and nine further task details
  (denied, replanned, overrun, known amounts) at 1280x800; local: budget, tasks, metrics, sync, task
  detail), light and dark, 0 console errors or CSP violations, 0 serious or critical Axe violations
  (axe-core 4.14.1, every captured page: the manifest lists the 150 scans).
- Console states now rendered from real synced data: admission deny (4 self-host, 3 managed) and
  approval required (1, self-host), automatic replans 1 and 3 (final state "escalated awaiting
  approval"), overruns (unclassified), known token amounts with estimate versus actual, on-budget
  met and missed.
- 3 walkthrough videos (webm, light, 1280x800: login to overview, tasks, task detail, exceptions,
  budget, policies; and the local dashboard task flow). sha256 and size in `videos` in the manifest;
  stored by sha256 in the private control-plane repository only (about 1.5 MB each).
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
`live_isolation` in the manifest: 29 checks per deployment (self-host 29/29, managed-equivalent
29/29). A second real tenant B sits beside tenant A in each deployment. Positive: each tenant lists
its own tasks and installations (both tenants by the exact set of task ids: B's ingested ids, A's
snapshot cross-checked against its Governor's own count of synced tasks; installations by membership) and reads its own task, installation and policy
fingerprints (HTTP 200). Negative: reading the other tenant's task or installation is 404 and
indistinguishable from a missing id (no existence oracle); anonymous, forged-cookie and bearer
requests are 401; tenant A's credential writing a record for tenant B's installation is exactly
403 and leaves B's task count unchanged. Live cross-tenant WRITES: B creates a policy, an assignment and a retention setting; A cannot
assign or read B's policy (404), A's settings patch changes A only, and B's policy, assignments
and settings are byte-identical afterwards. Also: anonymous access is refused on every
tenant-scoped read route; budget and policy views never mention the other tenant; the no-oracle
check compares status, body and content/cache headers. Credentials stay in memory and never reach
the record.

## Control-plane outage (local authority)
`live_outage`: the self-host control plane is stopped while its enrolled Governor keeps handling
real hooks. Exit codes equal the baseline, the preflight ran within the latency budget, and the
preflight headline and draft completion contract text are equal; the comparison fails if the
contract text is empty (it is not), and the normalised reply tuples are stored. Sync stays
`active` with rows pending and no gap, and the backlog is delivered after restart (20 -> 24 tasks).

`live_block_outage`: a REAL deny/block decision. The self-host Governor's shared monthly budget is
configured through `shared-budget init` and lowered with `--force` so that remaining ($0.10) is
below the turn hold ($0.40). The hook returns `decision: block` with the cooperative wording
("admission-bounded (cooperative) ... not provider quota", never "hard cap"). The identical
decision, exit code and reason text (state-dir path masked) is made before the outage, three times
during it, again after a local cap raise, two real tasks and a cap lowering while the control plane
is still down, and twice after restart. The two backlog tasks are delivered afterwards (24 -> 26).
Policy denials are advisory in hooks mode (the reply says so); the block comes from the budget.

## Live retention
`live_retention`: on the disposable e2e database, through the real routes only: ages set by ingesting
records closed 45 and 2 days ago, retention set with `PATCH /v1/tenant/settings`, deletion by
`libra-cp expire` (compose `expire`, profile ops). Tenant C (30 days): 3 old records removed, 2
recent kept. Tenant D (default 395 days) and the seeded tenant: untouched. A floored run
(`--retention-days-floor 30 --restore-id`) then removed D's 2 old records and kept the recent one;
`restore ack` succeeded for all 4 tenants. The floored run applies to every tenant in the stack, so it also deleted the 3 older records of the disposable isolation tenant B; "other tenants untouched" is asserted for the first run only, and the floored run's effect on other tenants is disclosed, not asserted. Counts only are printed or recorded.

## Local dashboard states (SYNTHETIC ledger fixtures, not real-provider evidence)
`local_dashboard_states` in the manifest and `screenshots/states/`: the real `libra-governor
dashboard` over ledgers built by the test-only generator (`docs/design/local-dashboard-state-
fixtures.md`), six sets at 1280x800, 820x1180 and 390x844 (168 screenshots: light and dark at three viewports,
including the offline set; the states run reported axe 0 serious/critical and 0 console problems, but the manifest's per-page axe list covers only the 150 console and local pages):

| Set | What it shows |
|---|---|
| full | 10 tasks: admit, deny, approval required, unknown and not-evaluated verdicts; overrun classes (none, avoidable, unclassified, not evaluable); replan counts 0, 2, 3 and "unknown"; outcome provenance from the Governor, from an outcome provider, unattested ("No authoritative attestation"), and conflicting ("Attestations disagree, so the outcome is shown as unknown"); a task that ran despite a cooperative deny |
| stale | only old activity; freshness reads "Freshness not reported" |
| empty | a ledger with no tasks |
| missing | no ledger file: "No tasks recorded yet" |
| corrupt | an unreadable ledger: red "Unavailable" card (wording is imprecise: says the schema is not current, tracked in HORO-2944) |
| offline | server stopped after load: the page says the dashboard server is unreachable and shows no rows (all three viewports, light and dark) |

## Not verified (see `not_verified` in the manifest)
Real-provider behaviour (all workloads are synthetic); USD amounts in the console (settled amounts
sync as tokens here, so cost per task and USD forecast stay unknown; the Governor's USD shared
budget is local); approval required in the managed-equivalent console (self-host only); overrun
classes avoidable/rational and outcome classes succeeded/failed (outcome authority needs a separate
principal, so tasks are unattested); replan count 2; the outcome source "this Governor" and the
`stale` view state (fixture-only: no real path produces them); loop detection flag; the restore
readiness 503 gate and audit read-back; reproducible-build proof for the binary; macOS peer-UID
semantics of the two-principal harness; hosted CI for the control plane; other browsers; any cloud or
production deployment; real-operator digest re-approval; frame-by-frame review of the videos.

## Field-set digest for operator re-approval
`c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d` (schema 0.2, Governor `437c1e5`;
unchanged from `2f17301`). Operators must run `libra-governor sync preview --json` and
`sync approve --expect <digest>` themselves. This run's approvals were on test installations only.

Console screenshots are stored by sha256 in the private `libra-control-plane` repository
(`docs/evidence/hybrid-e2e/`); local-dashboard screenshots are in `screenshots/local/` here.
Reproduce: `scripts/hybrid_e2e/run.py` (`up`, `seed`, `workload`, `isolation`, `retention`, `shots`, `outage`, `block-outage`, `manifest`, `down`) and
`scripts/hybrid_e2e/states_run.py` in that repository.
