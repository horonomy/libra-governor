# Libra Governor v0.0.5: enterprise shared budget (release-notes section, DRAFT)

**Release text for the owner's review. Not a release GO.** Tagging and
publishing is a separate founder decision. This section is not yet part of
`docs/release-notes/v0.0.5.md`; move it there only on the founder's decision for
the final candidate, after each sentence is re-checked against the evidence in
[`ACCEPTANCE-ENTERPRISE.md`](acceptance/ACCEPTANCE-ENTERPRISE.md). The feature
is merged to `main` (PRs #341-#349; final code SHA `82b37e1`). The whole
workspace passed locally at `82b37e1` (3552 tests). **Deviations, stated
plainly:** hosted CI did not run (R2 NOT RUN, `CI_UNAVAILABLE_EXTERNAL`: GitHub
Actions stopped org-wide since 2026-11-16, org budget 0, which is consistent with
but not a confirmed cause), and the PRs were
merged by an owner-authorized one-window admin merge rather than through the
owner-merge gate (R1 not met as written). Real-provider rechecks were not run
on `82b37e1`. The release candidate is the `main` commit that merges the
docs-only packet; its SHA is the one recorded in the sealed evidence.

## Enterprise shared budget (preview)

Guarantee label: **`admission-bounded-cooperative-authority-reserved`**.

If your company runs a budget authority service and you provide a connector
for it, every Claude Code turn on every Libra installation can draw from one
company pool held by that service. A turn starts only if the authority granted
a hold for it. If the authority denies, errors, times out or answers
inconsistently, the prompt is refused; in the tested scenarios Libra does not fall
back to the local cap alone or to unlimited while the `enterprise` block is present
(see the not-a-hard-cap caveat below). Settlements,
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

- Whole workspace at `82b37e1` (clean detached checkout, private target
  directory, 2026-11-23): `cargo fmt --all -- --check` rc 0; `cargo clippy
  --workspace --all-targets -j 4 -- -D warnings` rc 0; `cargo nextest run
  --workspace -j 4 --no-fail-fast` rc 0, 3552 run, 3552 passed, 42 skipped, 0
  failed. Two tests are flagged leaky (`launch_run`
  `ac4_sigterm_to_the_wrapper_never_reaches_a_decoy_or_an_escapee` and
  `ac5_a_process_started_outside_the_wrapper_is_never_governed`); they
  deliberately spawn escapees and are unchanged since v0.0.4. This is a local
  run, not hosted CI. An earlier measurement at `d01e326` (integration branch,
  before the merges) was 183 targets, 3560 passed, 42 ignored.
- Local path, no `enterprise` block: the 15 sample wire messages in
  `local_wire_goldens` (byte-identical to the base `42537c4`) and the local
  ledger-effects golden pass in the `82b37e1` run, as do 15 Claude hook/golden
  tests. The ledger golden compares the effects of one scripted local sequence
  in every pre-existing table, not file bytes (the new tables are additive).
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
  the authority applies as an amend. These are covered by tests in the
  workspace run above.
- Codex stays off: the named tests `shared_budget_codex`, `shared_budget_core`,
  `doctor_codex_golden` and `doctor_codex_enrolled` pass at `82b37e1`, including
  that without the enrolment marker every Codex settle is `not_configured` and
  writes zero rows, and that removing the marker returns settlement to inert.
- Sample authority: the example connector and fake budget service have 51 Python
  tests (a regex-anchoring fix landed in #343), covering each conformance
  obligation of the contract (`corporate-budget/conformance.md`); all 51 pass at
  `82b37e1` (`python3 -I -m unittest discover -s examples/corporate-budget-connector`,
  OK). There is no hosted CI job for these Python tests (HORO-2603, DEFERRED). The operator walkthrough
  (`corporate-budget/walkthrough.md`) is generated from a recorded journey run.
- Golden journey, nine scenarios, two daemons and one fictional USD 500
  pool, against a loopback fake authority and one binary (sha256 unchanged):
  concurrent admission, settle and charge once, crash recovery, lease lapse,
  fail-closed faults, block removal and rotation, rollback and re-enable. All
  scenarios passed and the driver exited 0. Re-run at `82b37e1` (clean tree
  `ab4c0d52998519423c15c6c4ac6c91dc941789c0`), one debug binary (sha256
  `12ba5caf7c80381cb1eb40ab0c06c7e6218d79b031fdc9dc1c1feb750f41f27b`, unchanged
  before, after and in every scenario). The earlier run on the integration tree
  at `d01e326` plus the harness is history. Admit latency at `82b37e1`
  (evidence, no threshold; debug build, python fake authority over loopback):
  p50 86.5 ms, p95 96.3 ms, max 117.3 ms, mean 84.9 ms over 100 admits.
- Not run: hosted CI (R2), any real authority, and the real-provider rechecks
  (A73, C7-Claude, C7-Codex) on `82b37e1`, which make billable calls under a
  zero-spend instruction; the last real-provider evidence is on `15c94e8` and
  is carried forward only for behavior the diff does not touch. The gateway is
  off by default on the `82b37e1` release binary (sha256
  `ef5cff518d4b038afd320e931a32659e505ba22e4da184ce039da9d153e223b7`): no
  `config.json`, no listener on port 18941, `gateway status` not running.
  Independent review:
  each of #341-#349 has an exact-head `OWNER-MERGE-REVIEW` (verdict PASS,
  blocking 0), in addition to the earlier slice, delta, whole-diff and
  full-area reviews. Open and recorded: two contract rows (the balance renewal
  and the doctor alarm for `conflict`) have no end-to-end test, a list of Low
  findings, and the HORO-2603 Mediums (the #342 expired-hold scan cost; no
  hosted CI job for the Python tests), both DEFERRED. A pre-existing timing test
  (`write_lock_cross_process`) failed three times in about 45 runs earlier (5.0
  s, 848 ms and 855 ms against a 500 ms bound; baseline 4 ms; HORO-2594); it is
  recorded, not changed, and passed in the `82b37e1` run.

Related: [operator guide](corporate-budget/operator-guide.md),
[contract](corporate-budget/contract.md),
[ADR-0027](adr/0027-enterprise-budget-authority.md).
