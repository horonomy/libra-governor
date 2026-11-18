# Enterprise shared budget: acceptance matrix (R11, HORO-2570)

Status: **living document; no requirement is yet proven end to end.** It maps
each owner requirement for the enterprise-provided shared budget to the slice
that implements it, the proof test that will show it, and an honest current
status. R11 in `docs/release-procedure-v0.0.5.md` is met only when every row
below is `PASS` at the final SHA, the evidence listed there is recorded, and
**`SKIP` is not `PASS`**. Design: ADR-0027; contract:
[`docs/corporate-budget/contract.md`](../corporate-budget/contract.md);
operator view: [`operator-guide.md`](../corporate-budget/operator-guide.md).

## Status vocabulary

| Status | Meaning |
|---|---|
| `MERGED` | On `main`. Says nothing about proof; see the proof column. |
| `OPEN-PR` | A PR exists and is not merged. |
| `LOCAL-UNVERIFIED` | Code exists in a local worktree only, not pushed or reviewed, and its tests were not independently run. |
| `NOT-STARTED` | No code. |

A proof test named below is **planned**: names are provisional until the slice
merges, and none has been run unless the status column says so.

## Slices

| Slice | Content | Status |
|---|---|---|
| P1 | ADR-0027, contract spec, JSON Schemas | `MERGED` (#340) |
| P2 | Extract the shared one-shot runner (`crates/oneshot-runner`) | `OPEN-PR` (#341) |
| P3 | `corporate-budget` crate: wire types, registration, binding checks | `LOCAL-UNVERIFIED` |
| P4 | Corporate-budget client (connector invoke, timeout, circuit breaker) | `NOT-STARTED` |
| P5 | Ledger journal `enterprise_budget_ops` | `OPEN-PR` (#342) |
| P6 | Daemon config (`enterprise` block) and admission hook | `NOT-STARTED` |
| P7 | Reconciler and `Reconcile` request | `NOT-STARTED` |
| P8 | Status, JSON, statusline and `doctor` | `NOT-STARTED` |
| P9 | Operator CLI (`corporate-budget ...`) | `NOT-STARTED` |
| P10 | Sample connector, fake authority, operator docs | `OPEN-PR` (#343, sample only; the docs in this slice are separate) |
| P11 | Golden journey (the end-to-end proof) | `NOT-STARTED` |

## Requirement matrix

Every requirement here is **unproven** until its proof test exists and passes.
The "Status" column is the status of the **implementing slices**, not of the
requirement.

| # | Owner requirement | Implementing slices | Proof test (planned) | Status |
|---|---|---|---|---|
| 1 | **One shared pool.** One USD 500 pool (50000 cents) is shared across sessions and agents on all installations; concurrent admission never exceeds it at the authority. | P4, P6, P10, P11 | `enterprise_budget_golden_journey::two_installations_one_pool_never_exceed_limit` (two daemons, two state dirs, two ledgers, one fake authority, about 64 parallel Admits, plus the authority audit log checked at every step) | P4 `NOT-STARTED`, P6 `NOT-STARTED`, P10 `OPEN-PR` (#343), P11 `NOT-STARTED` |
| 2 | **Budget / spend / remaining display.** Limit, spent, remaining, source, window, version, age and freshness are shown in `shared-budget status`, its JSON, the statusline and `doctor`, labelled apart from this installation's holds. None of them spawns the connector. | P8 | `enterprise_status_*` goldens: absent `enterprise` means byte-identical output; stale and unavailable rendering; statusline never spawns the connector; doctor Error matrix | `NOT-STARTED` (specified in the operator guide, section 4) |
| 3 | **Admission and settlement with an authorized company budget.** A turn starts only after the authority grants a hold; settle, charge and release reach the authority at least once and are applied exactly once; settled totals reconcile. | P3, P4, P5, P6, P7, P11 | `enterprise_budget_golden_journey::settled_totals_reconcile_across_installations`; per-slice: P6 granted/denied unit tests; P7 `settle_mirrored_once`, `charge_mirrored_once` | P3 `LOCAL-UNVERIFIED`, P4 `NOT-STARTED`, P5 `OPEN-PR` (#342), P6 to P7 `NOT-STARTED`, P11 `NOT-STARTED` |
| 4 | **No Core fork or rebuild for connector install or upgrade.** Install, upgrade and rollback of the connector use the already-built `libra-governor` binary; its sha256 is unchanged; digest drift fails closed until reapproval. | P3 (digest checks), P9, P10, P11 | `enterprise_budget_golden_journey::connector_upgrade_and_rollback_without_core_rebuild` (v1, then v2 refused until `approve`, then rollback; binary sha256 compared before and after, no cargo in between) | P3 `LOCAL-UNVERIFIED`, P9 `NOT-STARTED`, P10 `OPEN-PR` (#343, sample proves the connector is stateless only), P11 `NOT-STARTED` |
| 5 | **Unauthorized and wrong-pool rejection.** A bad credential is `not_authorized` and denies; a connector answering for another pool is `wrong_pool`, denies, and raises a doctor Error; a modified connector is digest drift and `config_invalid` until reapproved; the loaders reject each other's registration files. | P3, P4, P6, P8, P11 | `enterprise_budget_golden_journey::unauthorized_and_wrong_pool_deny`; P3 `binding_mismatch_per_field`, `quota_registration_rejected_and_reverse`; P4 fake-connector fixtures | P3 `LOCAL-UNVERIFIED`, P4 `NOT-STARTED`, P6 and P8 `NOT-STARTED`, P11 `NOT-STARTED` |
| 6 | **Stale and unavailable handling.** Outage denies a new prompt as `authority_unavailable` within the timeout bound, opens the circuit (no spawn for 30 s), keeps a live acked hold admitted, shows `stale` or `unavailable` with age, and the reconciler drains the backlog after recovery. | P4, P6, P7, P8, P11 | `enterprise_budget_golden_journey::outage_denies_closed_and_recovers`; P4 circuit state tests; P8 stale/unavailable goldens | all `NOT-STARTED` |
| 7 | **Concurrent claims, retries and delayed settlement without double charge.** Replayed settle returns the original; conflicting settle is surfaced, not retried; a daemon restart with pending ops causes no double charge; in-doubt reserve is recovered by `get` then `release`, never replayed; lease lapse becomes a provisional charge and a late settle amends it; over-settlement drives `remaining` negative and the next Admit is denied. | P5, P6, P7, P10, P11 | `enterprise_budget_golden_journey::{retries_and_duplicates_no_double_charge, in_doubt_reserve_recovered_by_get_release, crash_mid_reserve_never_renews, over_settlement_denies_next_admit, lease_lapse_then_late_settle}`; P5 `idempotent_transitions`, `pending_becomes_in_doubt_on_start`; sample service concurrency, lapse and idempotency tests (`python3 -m unittest`, exist in #343, not run by this slice) | P5 `OPEN-PR` (#342), P6 to P7 `NOT-STARTED`, P10 `OPEN-PR` (#343), P11 `NOT-STARTED` |
| 8 | **Local Claude Code and Codex paths unaffected.** With no `enterprise` block, wire bytes, ledger effects and public output are byte-identical, Codex (with the marker) behaves as before, `metered_pool_no_production_feed` and `egress_static_guard` pass unloosened, and the existing shared-budget suites pass unchanged. With the block, Codex stays ungated and doctor raises an Error. | P2, P5, P6, P8, P11 | no-enterprise wire goldens and ledger before/after; existing Claude S4 to S8, Codex C2 to C5 and metered-pool suites unchanged; `metered_pool_no_production_feed` extended, not loosened | P2 `OPEN-PR` (#341, quota-observation suite must stay green); the rest `NOT-STARTED` |

## HORO-2570 acceptance criteria 1 to 10 (E1) mapping

| E1 | Criterion (short) | Matrix rows |
|---|---|---|
| 1 | Hold granted only after authority grant; denial or failure denies; no local-only or unlimited fallback | 1, 3, 6 |
| 2 | Capability separate from quota observation; static guard extended | 5, 8 |
| 3 | Every response checked against the approved binding; mismatch fails closed and is named | 5 |
| 4 | Settle, charge, release via durable outbox, at least once and exactly once applied, across restart and outage | 3, 7 |
| 5 | In-doubt reserves resolved by `get` and `release`, never assumed | 7 |
| 6 | Two installations, one USD 500 pool, through the real CLI and daemon | 1, 3, 6, 7 |
| 7 | Connector upgrade and rollback against the same Core binary; drift fails closed | 4 |
| 8 | Status, JSON, statusline and doctor show the figures; none spawns the connector | 2, 6 |
| 9 | No `enterprise` block: Claude Code and Codex behaviour unchanged | 8 |
| 10 | Docs, runnable sample and fake authority, walkthrough and egress inventory merged; release text uses only the approved label | see below |

## Documentation deliverables (E1 criterion 10)

| Item | Status |
|---|---|
| ADR-0027, contract and schemas | `MERGED` (#340) |
| `docs/corporate-budget/operator-guide.md` | this slice, local, not pushed |
| This matrix | this slice, local, not pushed |
| Release notes draft (`docs/release-candidate-v0.0.5-enterprise-notes.md`) | this slice, local, not pushed |
| Runnable sample connector and fake authority | `OPEN-PR` (#343) |
| `walkthrough.md`, `conformance.md` | `NOT-STARTED` (the operator guide carries a specified-only walkthrough meanwhile) |
| `docs/egress-inventory.md` row | `NOT-STARTED` (operator guide section 6 is the interim statement) |

## Evidence R11 also requires

None recorded yet.

| Evidence | Status |
|---|---|
| Fail-closed table tests (outage, timeout, malformed reply, wrong pool, unauthorized, stale, unavailable, digest drift) all deny | not run |
| Local-path byte-identical goldens | not run |
| `metered_pool_no_production_feed` and `egress_static_guard` unloosened | not run for this feature |
| Sample authority passes the contract conformance items (request fence, settle `seq` amend/replay/conflict, settle-after-release, hinted charge after month end) | not run |
| Golden-journey log with its SHA | not run |
| Upgrade and rollback transcript with the unchanged Core binary sha256 | not run |
| Admit p50 and p95 latency on the release Mac (evidence, not a pass threshold) | not run |
| Release text uses only the label and carries the not-covered list | draft only |

## Not covered (so not in this matrix as a pass)

Codex, gateway mode, gauge-only enforcement, signed responses, token or request
units, HTTP transport, multiple pools, a hard cap. **Real-customer validation**
(real auth and principal-to-pool membership, window and reset semantics, settle
basis against billed USD, latency under load, `spent_other`, data-handling
approval, a real installed host) is listed separately, is **not** a v0.0.5 code
gate, and is not claimed.
