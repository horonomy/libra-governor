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
screenshots were taken: 16 per deployment (6 plain sessions and 10 rich ones), equal to each
Governor's own count of tasks revised for sync. The outage steps run afterwards and add more.

Governor under test: `b74f53461774910299301567972677a836e4ab9c` (origin/main), binary sha256
`ec8a9b03050e508a22c2eb6f03ed38b9f491aacb2142b45f432fb62576a77ef1` (it reports version 0.0.5: the
workspace version is not bumped on main, so the SHA and the sha256 identify it). Control plane: image
`libra-control-plane:e2e8` (`sha256:7147a980b60838604c4b1a7d059a2c5e8a9b817d7f1b6744251b6723ce671eeb`)
built from control-plane main `ea3ebaba7a52621f38c07b0e1c8dc64ee906cd05` (the same commit as the
harness checkout, so no product source differs). Both SHAs are the merged final integrated
candidate. All outputs here come from ONE clean run (`seq6`: one stack instance, started
2026-12-19 12:49:09Z, last step 13:13:44Z UTC); every step exited 0. The v5 evidence (Governor
`942b900`, image `e2e7`) is superseded and removed. The regression suites for both SHAs (Governor:
fmt, clippy, nextest 3894 passed / 48 skipped, public-product checks, web typecheck/lint/test/build/
openapi; control plane: ruff, mypy, pytest 537 passed, vendored-UI check, web typecheck/lint/test
156 passed/build/openapi) passed before the run.

## Result
- 150 screenshots (console: overview, forecast, exceptions, budget, policies, tasks, task
  detail for two deployments; the first task detail at all viewports and nine further task details
  (denied, replanned, overrun, known amounts) at 1280x800; local: budget, tasks, metrics, sync, task
  detail), light and dark, 0 console errors or CSP violations, 0 serious or critical Axe violations
  (axe-core 4.14.1, every captured page: the manifest lists the 150 scans).
- Console states rendered from real synced data (identical counts in both deployments, 16 tasks):
  admit 13, deny (ran despite a cooperative deny) 3, approval required 0, unclassified overrun 3,
  loop detected "none reported (this version does not set this flag)", known token amounts with
  estimate versus actual, on-budget met and missed. Approval required was NOT produced in this run
  (the approval-phase session resolved to a deny); it is rendered only from the synthetic fixture
  set below. Loop detected, avoidable overrun and unclassified overrun are separate rows on the
  Exceptions page (checked by eye, not asserted).
- 3 walkthrough videos (webm, vp9, light, 1280x800, 8 to 12 s each). Console: overview, tasks, task
  detail, tasks, exceptions, budget, policies (the recording starts after login). Local: budget,
  tasks, task detail, tasks, metrics, sync. sha256 and size in `videos` in the manifest; stored by
  sha256 in the private control-plane repository only (1.2 to 1.8 MB each). See Video review.
- Parity, as text-presence checks on the rendered task detail at 1280x800 (not a full visual
  comparison), every configuration: replan section, admission section, "The admission limit is
  cooperative" wording, unknown rendered as unknown, never the word "bill", no hard-cap claim. The
  consoles also show the "never sent to the control plane" privacy sentence; the local dashboard
  has no such per-task sentence, so its read-only footer is checked instead (its "never synced"
  list is on the Sync page).
- Earlier runs of this harness found a real defect: the local dashboard violated its own CSP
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
`active` with rows pending and no gap, and the backlog is delivered after restart (16 -> 20 tasks; 3 sessions during the outage, 4 records pending while down, no sync gap). The outage JSON still says a deny under outage was not exercised: that sentence refers to this step only; `live_block_outage` covers it.

`live_block_outage`: a REAL deny/block decision. The self-host Governor's shared monthly budget is
configured through `shared-budget init` and lowered with `--force` so that remaining ($0.10) is
below the turn hold ($0.40). The hook returns `decision: block` with the cooperative wording
("admission-bounded (cooperative) ... not provider quota", never "hard cap"). The identical
decision (`block`, exit 0) and reason text (state-dir path masked) is made once before the outage, three
times during it, once after a local cap edit during it, and twice after restart; all four sets are
equal. The two backlog tasks are delivered afterwards (20 -> 22).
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

## Video review (frame by frame, one reviewer)
Method: ffmpeg 1 fps frames, scene-change frames (score above 0.08, with timestamps), contact
sheets (viewed, stored in the private repository under `videos/review/`), luma statistics,
freeze (2 s) and black detection, a per-frame luma-range scan at 25 fps for uniform frames, and
full-resolution frames for the console Tasks page. Scope
limit: the scripted walk-through does not scroll, so only the first 800 px of each page is on
video; the screenshots cover the rest. Details per video are in `video_review` in the manifest.

| Video (sha256 prefix) | Length | Sequence | Black frames | Near-uniform background frames (25 fps scan) | Freeze of 2 s or more | Findings |
|---|---|---|---|---|---|---|
| self-host console (`37e27642`) | 11.60 s | Overview, Tasks, Task detail, Tasks, Exceptions, Budget, Policies | 0 | 4, one frame (0.04 s) each, at 0.00, 1.60, 3.08, 7.40 s | 1 (Policies held 8.88 s to the end, about 2.7 s) | no error or overlay frames; light, 1280x800; starts after login; task ids on one line (v5 wrap defect gone) |
| managed-equivalent console (`151e66a5`) | 10.24 s | same | 0 | 4, one frame each, at 0.00, 4.48, 5.92, 7.36 s | 0 | same as self-host; task ids on one line |
| local dashboard (`a5607e6c`) | 7.96 s | Budget, Tasks, Task detail, Tasks, Metrics, Sync | 0 | 0 | 1 (Budget held 0.04 to 2.4 s) | no error or overlay frames; "Freshness not reported" on Budget; 3 unclassified overruns on Metrics |

Uniform frames: a per-frame luma-range scan at the native 25 fps (range below 16; the stricter
range below 12 finds 0.00 and 1.60 s for self-host and 0.00, 4.48 and 5.92 s for managed) lists
them above: each is a single frame at a route change, and the first frame of the two console
recordings, where the app shell is not yet painted. The managed frame at 4.48 s was viewed (all
background) and the frame 0.04 s earlier is fully painted; the others were identified by luma
range only. A transient unpainted frame, an observation and not an error page. The review was
redone for the v6 videos.

Task-id wrap (found in v5, fixed in control-plane #43): in the console Tasks list at 1280x800
every 8-character task id is on one line in both deployments (viewed at full resolution in the
5.0 s self-host video frame and in `tasks-1280x800.png` of both). The local dashboard shows
full 36-character UUIDs, which wrap at a hyphen onto two lines; they are not truncated. Not
defects: the pages are cut at the 800 px fold (no scrolling in the script).

## Not verified (see `not_verified` in the manifest)
- Real-provider behaviour (all workloads are synthetic).
- USD amounts in the console (settled amounts sync as tokens here); the Governor's USD shared
  budget is local.
- Admission verdict approval required in the consoles: 0 tasks in this run in both deployments;
  rendered only from the synthetic fixture set (an earlier run produced 1 in self-host, so it
  is not reproducible on demand).
- Overrun classes avoidable/rational and outcome classes succeeded/failed; **attested outcomes**
  (outcome authority needs a separate principal, so every task is unattested).
- Replan count 2 live; the outcome source "this Governor" and the `stale` view state (fixture-only).
- `loop_detected`: Governor `b74f5346` does not set the flag; that loop, regret and overrun are
  distinct signals (ADR-0028 D8a) was checked by eye on the Exceptions page, with no automated
  assertion.
- Freshness: the local dashboard shows "Freshness not reported" for a live ledger; the producer
  of a freshness value is not exercised (investigated in libra-governor #383), so a live
  fresh/stale transition is NOT_VERIFIED.
- The restore readiness 503 gate and audit read-back for expire/restore.
- Reproducible-build proof for the binary; macOS peer-UID semantics of the two-principal harness
  (ran in a Linux container); hosted CI for both repositories; other browsers; any cloud or
  production deployment; real-operator digest re-approval.
- Videos: reviewed as described above by one reviewer, covering only the scripted walk-through.

Now exercised (previously listed as not verified): a real deny/block decision across a
control-plane outage (`live_block_outage`) and live retention with `libra-cp expire`
(`live_retention`).

## Field-set digest for operator re-approval
`c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d` (schema 0.2, Governor `b74f5346`; identical to the digest approved on both test installations in this run). Operators must run `libra-governor sync preview --json` and
`sync approve --expect <digest>` themselves. This run's approvals were on test installations only.

Console screenshots are stored by sha256 in the private `libra-control-plane` repository
(`docs/evidence/hybrid-e2e/`); local-dashboard screenshots are in `screenshots/local/` here.
Reproduce: `scripts/hybrid_e2e/run.py` (`up`, `seed`, `workload`, `isolation`, `retention`, `shots`, `outage`, `block-outage`, `manifest`, `down`) and
`scripts/hybrid_e2e/states_run.py` in that repository.
