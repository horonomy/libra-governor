# Local dashboard: ledger freshness and the `stale` view state (HORO-2944)

Status: findings, no code change. Repo as of `origin/main` 437c1e5 (still true at a later main; no freshness code has changed).

## Question

`docs/api/libra-local-dashboard-v1.yaml` defines the `stale` view state and a
`LedgerFreshness` field that the dashboard "passes through". Today
`crates/cli/src/dashboard_model.rs` reports `ledger_freshness: null` on the
budget and on every task, and no backend path produces `stale`. Does the
acceptance contract require a producer, and is there an honest source?

## What the contract says

- ADR-0028 (the dashboard decision) and the OpenAPI honesty rules say freshness
  is "passed through, not recomputed", and "unknown is reported as unknown".
  Neither says a producer must exist in 0.0.6. The schema allows `null`.
- ADR-0022 owns `LedgerFreshness`. Its stated scope is the task budget envelope
  (`task_budgets` and `reservations`): "has this envelope's own ledger row been
  touched recently enough to trust". Threshold is the daemon's
  `reservation_ttl_secs`.
- The only producer is the daemon: `budget_reading` in
  `crates/daemon/src/server.rs` fills `StatusResult.task_budget_freshness` (and
  the owner `Query` route fills `budget_freshness`) for one task, the
  session's current one, when that task has a budget row. There is no aggregate
  and no value for the shared monthly budget.
- The release QA record (`docs/evidence/v0.0.6/hybrid-e2e/README.md` "Not verified", and `not_verified` in its `manifest.json`) already lists "stale view state; ledger freshness" among
  the accepted NOT_VERIFIED limits, and
  `docs/design/local-dashboard-state-fixtures.md` states that budget freshness
  is not reported.

## Why there is no honest source for the dashboard

1. The dashboard's budget panel shows the shared monthly budget (ADR-0026). Its
   source, `libra.shared-budget-status.v1`, carries no `LedgerFreshness`, and
   ADR-0022 does not cover `shared_pool_reservations` ("out of scope").
2. Task rows are read from the ledger read-only. Computing a freshness there
   would mean recomputing ADR-0022's classifier in the CLI with a threshold it
   does not know (the daemon's configured TTL), which the contract forbids
   ("passed through, not recomputed") and which would be wrong in practice: every
   closed task's rows are terminal, so any closed task older than one lease
   (900 s by default) would read `stale`, which says nothing about trust.
3. Asking the daemon would change the dashboard's rule that it never spawns or
   depends on the daemon, and the daemon answers per current task, not per
   listed task.

Fabricating a value from any of these would present an unmeasured thing as
measured, so nothing was wired.

## Decision

No code change. `ledger_freshness` stays `null` (unknown) and `stale` stays
unreachable in 0.0.6; both are recorded limits, shown in the fixtures document.
The `stale/` fixture set shows old ledger activity, not a stale authority
answer; its test already asserts that `ledger_freshness` is null.

## What a future producer would need (not decided here)

- A defined meaning for a shared-budget freshness (ADR-0022 explicitly excludes
  it), or a per-task meaning for open tasks only, with the threshold passed by
  the daemon rather than recomputed.
- A founder decision if it could change what an operator is told about the
  budget guarantee (ADR-0022: "a material user-visible budget guarantee
  change").

ADR-0015 gauge freshness: the dashboard has no gauge-freshness field either, so the same pass-through (null) applies.
