# Libra Governor v0.0.5: enterprise shared budget (release-notes section, DRAFT)

**Draft for the owner's release review. Not a release GO.** Tagging and
publishing is a separate founder decision. Paste into
`docs/release-notes/v0.0.5.md` only after R11 in
`docs/release-procedure-v0.0.5.md` is met at the final SHA and each sentence is
re-checked against the evidence in
[`ACCEPTANCE-ENTERPRISE.md`](acceptance/ACCEPTANCE-ENTERPRISE.md). At the time
of writing the feature is implemented on the integration branch (`d01e326`),
the whole workspace passed locally at that head, a nine-scenario journey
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
   is not mirrored), rewrite the installation binding, or stop the daemon. A
   plain copy or restore of a state directory is detected and refused (it sends
   nothing under the original installation id; `rotate-installation-id
   --abandon-copied-ops` abandons its copied owed operations, so a restored
   backup's unmirrored spend stays unmirrored); a block-level disk or VM clone
   keeps inode numbers and is not detected. Authority responses are not signed.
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

- Whole workspace at `d01e326`: fmt, clippy `-D warnings`, compile and tests
  all exit 0 (183 targets, 3560 passed, 0 failed, 42 ignored; the 20x lock loop
  is counted separately), local run.
- Local path, no `enterprise` block: 15 sample wire messages are byte-identical
  to the base `42537c4`, and one scripted local ledger sequence leaves the same
  rows in every pre-existing table as on the base (effects compared, not file
  bytes: the new tables are additive).
- Fault handling: garbage, trailing, oversize and mismatched connector output,
  a crash before apply and a timeout each deny the prompt, leave one in-doubt
  operation and open the circuit. A connector changed after approval is denied
  by prompt admission and by the pre-tool check without running it. The
  connector path-permission check (owner and write bits of the connector, its
  runtime files and every directory on their path) runs before every spawn as
  well as in the CLI. A copied or restored state directory is detected and
  refused: it admits nothing and sends nothing under the original installation
  id, and its copied owed operations are abandoned on rotation, never sent. A
  late `Stop` after a locally expired hold is mirrored as a second settle that
  the authority applies as an amend.
- Sample authority: the example connector and fake budget service pass a
  50-test suite that covers each conformance obligation of the contract
  (`corporate-budget/conformance.md`). The operator walkthrough
  (`corporate-budget/walkthrough.md`) is generated from the recorded journey run.
- Golden journey, nine scenarios, two daemons and one fictional USD 500
  pool, against a loopback fake authority and one binary (sha256 unchanged):
  concurrent admission, settle and charge once, crash recovery, lease lapse,
  fail-closed faults, block removal and rotation, rollback and re-enable. All
  scenarios passed and the driver exited 0, on the tree that contains
  `d01e326` plus the harness. Admit latency on the release Mac (evidence, no
  threshold; debug build, fake connector over loopback): p50 82.3 ms, p95
  85.3 ms over 100 admits.
- Not run: hosted CI and any real authority. Independent review covered the
  slice heads, a delta review of the final-round commits, a whole-diff review
  of the integration pull request, three full-area reviews of the ledger
  operations, the corporate budget command and the enterprise tests, a full
  read of the connector client, wire decoding, response binding and the
  daemon's spawn path, and reviews of the fixes those raised. Open, recorded in
  the pull request and the acceptance matrix: two
  contract rows (the balance renewal and the doctor alarm for `conflict`) have
  no end-to-end test, and a list of Low findings. A pre-existing timing test
  (`write_lock_cross_process`) failed three times in about 45 runs (5.0 s,
  848 ms and 855 ms against a 500 ms bound; baseline 4 ms; HORO-2594); it is
  recorded, not changed, and passed 20 of 20 on each of the last three heads.

Related: [operator guide](corporate-budget/operator-guide.md),
[contract](corporate-budget/contract.md),
[ADR-0027](adr/0027-enterprise-budget-authority.md).
