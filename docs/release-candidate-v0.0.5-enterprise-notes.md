# Libra Governor v0.0.5: enterprise shared budget (release-notes section, DRAFT)

**Draft for the owner's release review. Not a release GO.** Tagging and
publishing is a separate founder decision. Paste into
`docs/release-notes/v0.0.5.md` only after R11 in
`docs/release-procedure-v0.0.5.md` is met at the final SHA and each sentence is
re-checked against the evidence in
[`ACCEPTANCE-ENTERPRISE.md`](acceptance/ACCEPTANCE-ENTERPRISE.md). At the time
of writing the feature is implemented on the integration branch (`21f2c5a`),
the whole workspace passed locally at that head, an eight-scenario journey
passed against one unchanged binary, and hosted CI has not run
(`CI_UNAVAILABLE_EXTERNAL`: the org Actions budget is exhausted).

## Enterprise shared budget (preview)

Guarantee label: **`admission-bounded-cooperative-authority-reserved`**.

If your company runs a budget authority service and you provide a connector
for it, every Claude Code turn on every Libra installation can draw from one
company pool held by that service. A turn starts only if the authority granted
a hold for it. If the authority denies, errors, times out or answers
inconsistently, the prompt is refused; Libra never falls back to the local cap
alone or to unlimited while the `enterprise` block is present. Settlements,
charges and releases are mirrored to the authority from a durable journal and
applied once by request id. The company figures Libra shows are the
authority's, with their age.

**This is a cooperative preview, not a hard spending cap.** Spend inside a
running turn is not stopped; the authority may go over its limit and then
denies new holds.

### New for operators

- `libra-governor corporate-budget register | approve | list | show | enable |
  disable | test | verify | rotate-installation-id`. `approve` measures the connector
  itself and requires `--yes --expect <fingerprint>` from the preview.
- An `enterprise: { "registration_id": ... }` block in `shared-budget.json`.
- Authority figures, freshness, breaker, backlog, rejected ops and orphan
  expiries in `shared-budget status`, its JSON, the legacy statusline segment
  and `doctor`. None of them runs the connector.
- A connector change, upgrade or rollback needs re-approval and no rebuild of
  `libra-governor`.

See the [operator guide](corporate-budget/operator-guide.md).

### Limits

1. Not a hard cap; in-turn overshoot is possible.
2. `monthly_cap_usd_cents` stays required and is a per-installation ceiling,
   not your share of the company pool.
3. Amounts are Libra's list-price-equivalent estimates (or flat holds), not
   your invoice.
4. The connector, its credential, network path and egress are yours. Libra
   ships the contract and schemas, no connector for any real service.
5. Same-user trust boundary: a process of the same OS user can edit the
   config, ledger or connector, delete the `enterprise` block (the pool then
   falls back to the local cap; `doctor` reports it and spend booked meanwhile
   is not mirrored), clone a state directory, or stop the daemon. Authority
   responses are not signed.
6. Spend that bypasses Libra hooks is not counted unless the authority reports
   it as `spent_other`. Subagents are charged after the fact.

### Not covered in this release

- **Codex.** Codex lanes keep the local path and never reach the authority.
  `doctor` reports an Error (`enterprise_codex_unsupported`) when the Codex
  marker and the `enterprise` block coexist.
- **Gateway mode.** `enterprise` with `enforcement = "gateway"` is an invalid
  config and denies every prompt.
- A hard cap, signed responses, token or request units, HTTP transport, more
  than one pool per installation.
- **Real-customer validation.** No real enterprise budget service, identity,
  window semantics, latency under load or installed host has been exercised.

### What was tested

Nothing below may be claimed beyond this list.

- Whole workspace at `21f2c5a`: fmt, clippy `-D warnings`, compile and tests
  all exit 0 (181 targets, 3533 passed, 0 failed, 40 ignored), local run.
- Golden journey, eight scenarios, two daemons and one fictional USD 500
  pool, against a loopback fake authority and one binary (sha256 unchanged):
  concurrent admission, settle and charge once, crash recovery, lease lapse,
  fail-closed faults, block removal and rotation, upgrade and rollback. All
  scenarios passed (93 recorded checks) and the driver exited 0, on the tree
  that contains `21f2c5a` plus the hardened harness.
- Not covered by the journey: settle `seq` amend and a release mirror outside
  recovery.
- Not run: hosted CI, byte-identical no-`enterprise` goldens, Admit latency,
  any real authority. Independent review covered the slice heads, a delta
  review of the final-round commits, a whole-diff review of the integration
  pull request at `e5ff5dd`, a review of the two later status/doctor
  commits, three full-area reviews of the ledger operations, the corporate
  budget command and the enterprise tests, a review of the fixes those
  raised and a review of the test hardening that followed. Open, recorded in
  the pull request and the acceptance matrix: the directory-permission check
  is not repeated at the daemon's spawn, a cloned state directory must rotate
  its installation id and the drain runs under the shared id first, the fake
  authority is more permissive than the contract, and a few contract
  fail-closed rows (error `internal`, timeout, malformed or over-cap output,
  envelope or echo mismatch, the balance renewal) have no end-to-end test. A
  pre-existing timing test (`write_lock_cross_process`) failed twice in about
  25 runs on a loaded host (848 ms and 5.0 s against a 500 ms bound; baseline
  4 ms); it is recorded, not changed.

Related: [operator guide](corporate-budget/operator-guide.md),
[contract](corporate-budget/contract.md),
[ADR-0027](adr/0027-enterprise-budget-authority.md).
