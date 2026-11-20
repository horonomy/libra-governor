# Enterprise shared budget: acceptance matrix (R11, HORO-2570)

Living document. Subject: integration head `a36196d`
(`v0.0.5/HORO-2570/feat/enterprise_integration`: P6 admission, P7 reconciler,
P8 status/doctor, P9 CLI). R11 in `docs/release-procedure-v0.0.5.md` is met
only when every row is `PASS` at the final SHA; **a skipped or unrun check is
not `PASS`**. Design: ADR-0027; contract:
[contract.md](../corporate-budget/contract.md); operator view:
[operator-guide.md](../corporate-budget/operator-guide.md).

## Status vocabulary

`PASS`, `FAIL`, `BLOCKED`, `NOT_RUN`, `DEFERRED`, `NOT_VERIFIED`. A row is
`PASS` only with executed evidence **at the head named in its evidence cell**
and that head is the release candidate. Evidence from an earlier head makes a
row `NOT_VERIFIED` at the integration head, with the evidence pointed to. No
row is `PASS` today: no run exists at `a36196d`.

## Executed evidence (job outputs)

Directory: `libra-release-evidence/v0.0.5-20261029/ent-jobs/`. Each ran fmt,
clippy `-D warnings` and tests with a private target dir and `SIGINT` reset.
All heads below are ancestors of `a36196d`; none is `a36196d`.

| Output | Head | Scope | Result |
|---|---|---|---|
| `p6-fix-verify.out` | `3963a64` (P6 admission fix branch) | workspace | fmt 0, clippy 0, tests exit 0 (2350 passed, 12 ignored) |
| `p6-fix-verify-2.out` | `ee3fa7b` (P6 fix branch) | workspace | fmt 0, clippy 0, tests exit 0 (1836 passed, 12 ignored; `enterprise_admission` 28) |
| `p7-verify-2.out` | `e8da120` (P7 reconciler branch) | `-p libra-governor-daemon` (clippy: daemon, protocol) | fmt 0, clippy 0, tests exit 0 (970 passed, 7 ignored; `enterprise_admission` 34) |
| `p8-verify.out` | `881f864` (P8 status/doctor branch) | daemon, protocol, cli | fmt 0, clippy 0, tests exit 0 (1936 passed, 12 ignored; `enterprise_admission` 26, `enterprise_status` 11) |
| `p9-verify.out` | `f14f7f3` (P9 CLI branch) | corporate-budget, cli | fmt 0, clippy 0, tests exit 0 (962 passed, 5 ignored; `corporate_budget_cli` 14) |
| `ent-integ-1.out` | `b340bec` (first integration merge) | workspace | **FAIL**: fmt exit 1, clippy 101, compile 101 (merged `enterprise_admission.rs` had an unclosed delimiter); no test ran. Repaired by `8a627ed`, which is in `a36196d` and has not been re-run |
| `ent-integ-2.out` | `a36196d` intended | workspace | **NOT_RUN**: output is the queued state of heavy job `q000854` only |
| `ENT-VERIFY-3-SUMMARY.md` | P3/P4/P6 old heads | per slice | Baseline only, superseded; says it is not a pass candidate |

Not run at all: the golden journey, a two-installation CLI-level run, the
upgrade/rollback transcript, Admit latency.

## Slices

| Slice | Content | State at `a36196d` |
|---|---|---|
| P1 | ADR-0027, contract, schemas | merged (#340) |
| P2 | Shared one-shot runner | in tree (#341 not independently re-verified here) |
| P3, P4 | `corporate-budget` crate: wire, registration, binding, client, breaker | in tree; tests `crates/corporate-budget/tests/*` ran inside the workspace runs above |
| P5 | Ledger journal `enterprise_budget_ops` | in tree; `crates/ledger/tests/enterprise_ops.rs` |
| P6 | `enterprise` block, admission | in tree; `crates/daemon/tests/enterprise_admission.rs` |
| P7 | Reconciler, tick, `Reconcile` request | in tree; `enterprise_tick.rs` unit tests, `enterprise_admission.rs` |
| P8 | Status, JSON, statusline, doctor | in tree; `crates/daemon/tests/enterprise_status.rs` |
| P9 | `corporate-budget` CLI | in tree; `crates/cli/tests/corporate_budget_cli.rs` |
| P10 | Operator docs, this matrix, release notes | this branch; sample connector is a separate PR (#343), not in this tree |
| P11 | Golden journey | not started |

## Requirement matrix

| # | Owner requirement | Evidence pointer | Status |
|---|---|---|---|
| 1 | One USD 500 pool shared across installations; concurrent admission never exceeds it at the authority | `crates/daemon/tests/enterprise_admission.rs::concurrent_installations_never_over_reserve_one_500_dollar_pool` (passed in `p6-fix-verify-2.out` at `ee3fa7b` and `p8-verify.out` at `881f864`, against `fake_authority.py`); CLI-level golden journey not built | NOT_VERIFIED (daemon-level test passed at earlier heads; no run at `a36196d`; no golden journey) |
| 2 | Limit, spent, remaining, window, version, age, freshness shown in `shared-budget status`, JSON, statusline and `doctor`; none spawns the connector | `crates/daemon/tests/enterprise_status.rs` (11 passed at `881f864`, `p8-verify.out`); view/doctor unit tests in `crates/cli/src/{shared_budget_view,doctor_cmd}.rs` | NOT_VERIFIED (earlier head) |
| 3 | A turn starts only after an authority grant; settle, charge, release reach the authority at least once and are applied once | `enterprise_admission.rs::{a_new_hold_is_granted_by_the_authority_and_journalled_acked, settled_and_released_holds_are_mirrored_exactly_once, a_post_hoc_charge_is_mirrored_once_under_its_own_id}`; `crates/ledger/tests/enterprise_ops.rs` (`p6-fix-verify-2.out`, `p7-verify-2.out`, `p8-verify.out`) | NOT_VERIFIED (earlier heads) |
| 4 | Connector upgrade and rollback with no Core rebuild; digest drift fails closed | Drift: `corporate_budget_cli.rs::a_connector_change_after_approval_is_drift_and_fails_closed` and `enterprise_status.rs::connector_drift_after_approval_fails_without_running_it` (`p9-verify.out`, `p8-verify.out`). Upgrade/rollback transcript with unchanged binary sha256: none | Drift: NOT_VERIFIED (earlier heads). Upgrade/rollback transcript: NOT_RUN |
| 5 | Unauthorized and wrong-pool rejection; modified connector is drift; loaders reject each other's files | `enterprise_admission.rs::{a_response_for_the_wrong_pool_is_not_trusted, an_unapproved_registration_denies_config_invalid_without_a_connector_call}`; `crates/corporate-budget/tests/{binding,registration}.rs`; no unauthorized-credential test with a real connector | NOT_VERIFIED (earlier heads) |
| 6 | Outage denies closed within the timeout bound, opens the circuit, keeps an acked hold admitted, reconciler drains after recovery | `enterprise_admission.rs::{an_unavailable_authority_fails_closed_and_the_circuit_denies_before_journalling, an_open_circuit_leaves_the_old_hold_in_service, check_admits_only_a_lane_the_authority_acknowledged}`; tick unit tests in `enterprise_tick.rs` | NOT_VERIFIED (earlier heads); no end-to-end outage and recovery run |
| 7 | No double charge on retries, restart, in-doubt, lapse | `enterprise_admission.rs::{a_lost_answer_is_recovered_by_get_then_release_exactly_once, a_crash_between_the_journal_and_the_connector_call_recovers_exactly_once, a_lease_that_elapses_in_a_running_daemon_expires_the_hold_never_releases_it, a_superseded_expiry_is_mirrored_as_a_local_expiry_settle_never_a_release, recovery_resumes_at_release_when_a_one_call_pass_ran_out_of_budget, rotating_the_installation_id_drains_what_is_owed_first}`; `enterprise_ops.rs` | NOT_VERIFIED (earlier heads). Settle `seq` amend is allocated by the ledger but unreachable from the daemon in v0.0.5 (documented in `enterprise_budget.rs`); not proven end to end |
| 8 | Local and Codex paths unaffected without the block; with the block Codex stays ungated | Codex stays local: `enterprise_admission.rs::a_codex_lane_stays_local_and_never_reaches_the_authority`; `egress_static_guard` and `metered_pool_no_production_feed` ran green inside `p8-verify.out` but were not checked for loosening; byte-identical no-block goldens not located. **`doctor` does not raise an Error for the Codex marker plus `enterprise`** (ADR-0027 says it should): not implemented | Codex-stays-local: NOT_VERIFIED. Byte-identical goldens: NOT_RUN. doctor Error: FAIL (not implemented) |
| 9 | Integration at `a36196d`: workspace fmt, clippy, tests | `ent-integ-1.out` (`b340bec`) FAIL; `ent-integ-2.out` queued | FAIL at `b340bec` (repaired in `8a627ed`); NOT_RUN at `a36196d` |

## HORO-2570 acceptance criteria 1 to 10 (E1)

| E1 | Criterion (short) | Rows | Status |
|---|---|---|---|
| 1 | Grant before hold; denial or failure denies; no local-only or unlimited fallback | 1, 3, 6 | NOT_VERIFIED |
| 2 | Capability separate from quota observation; static guard extended | 5, 8 | NOT_VERIFIED (guard extension unchecked) |
| 3 | Every response checked against the approved binding; mismatch fails closed | 5 | NOT_VERIFIED |
| 4 | Settle, charge, release via durable journal, across restart and outage | 3, 7 | NOT_VERIFIED |
| 5 | In-doubt reserves resolved by `get` then `release`, never assumed | 7 | NOT_VERIFIED |
| 6 | Two installations, one USD 500 pool, through the real CLI and daemon | 1 | NOT_RUN (daemon-level only; no CLI golden journey) |
| 7 | Upgrade and rollback on the same Core binary; drift fails closed | 4 | NOT_RUN (transcript); drift NOT_VERIFIED |
| 8 | Status, JSON, statusline, doctor show the figures; none spawns the connector | 2 | NOT_VERIFIED |
| 9 | No block: Claude Code and Codex unchanged | 8 | NOT_RUN (byte-identical goldens) |
| 10 | Docs, runnable sample and fake authority, walkthrough, egress inventory; release text uses only the label | below | see below |

## Documentation deliverables (E1 criterion 10)

| Item | Status |
|---|---|
| ADR-0027, contract, schemas | present on the base (merged, #340); review not re-run here |
| Operator guide, this matrix, release notes | NOT_VERIFIED (written from code at `a36196d`; unreviewed) |
| Runnable sample connector and fake authority for operators | DEFERRED (#343 is not in this tree; the daemon test fixture `crates/daemon/tests/fixtures/fake_authority.py` is test-only) |
| `walkthrough.md`, `conformance.md` | NOT_RUN (not written) |
| `docs/egress-inventory.md` row for the connector | NOT_RUN (no enterprise row exists) |

## Other evidence R11 requires

| Evidence | Status |
|---|---|
| Fail-closed table tests (outage, timeout, malformed, wrong pool, unauthorized, stale, unavailable, digest drift) | NOT_VERIFIED: tests exist, passed at earlier heads; no `a36196d` run |
| Local-path byte-identical goldens | NOT_RUN |
| `metered_pool_no_production_feed` and `egress_static_guard` unloosened | NOT_VERIFIED |
| Sample authority passes the contract conformance items | NOT_RUN |
| Golden-journey log with its SHA | NOT_RUN |
| Upgrade and rollback transcript | NOT_RUN |
| Admit p50 and p95 latency on the release Mac | NOT_RUN |
| Release text uses only the label and carries the not-covered list | NOT_VERIFIED (draft: [release notes](../release-candidate-v0.0.5-enterprise-notes.md)) |

## Not covered (not a pass, not claimed)

Codex lanes, gateway mode, gauge-only enforcement, signed responses, token or
request units, HTTP transport, multiple pools, a hard cap. **Real-customer
validation** (real auth and principal-to-pool membership, window and reset
semantics, settle basis against billed USD, latency under load, `spent_other`,
data-handling approval, a real installed host) is `DEFERRED`: not a v0.0.5 code
gate and not claimed.
