# Enterprise shared budget: acceptance matrix (R11, HORO-2570)

Living document. Subject: integration head `4d70201046fac94c7cb592cac6f8cc32b3e3a6f9` (tree `69ef0948`)
(`v0.0.5/HORO-2570/feat/enterprise_integration`: P3 to P9 plus the status and
doctor alarm work). R11 in `docs/release-procedure-v0.0.5.md` is met only when
every row is `PASS` at the final SHA; **a skipped or unrun check is not
`PASS`**. Design: ADR-0027; contract:
[contract.md](../corporate-budget/contract.md); operator view:
[operator-guide.md](../corporate-budget/operator-guide.md).

## Status vocabulary

`PASS`, `FAIL`, `BLOCKED`, `NOT_RUN`, `DEFERRED`, `NOT_VERIFIED`. CI states are
kept apart: `CI_UNAVAILABLE_EXTERNAL` is never written as `CI_PASS`, and a local
run is not hosted CI. A row is `PASS` only with a named passing test or job
output at a head that contains the code, named in its evidence cell.

## Executed evidence (job outputs)

Directory: `libra-release-evidence/v0.0.5-20261029/ent-jobs/`. Runs use a
private target dir and `SIGINT` reset.

| Output | Head | Scope | Result |
|---|---|---|---|
| `ent-integ-3.out` | `02b6613` (integration) | whole workspace | fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 180 targets (181 `test result` lines), 3514 passed, 0 failed, 40 ignored |
| `ent-integ-14.out` | `4d70201046fac94c7cb592cac6f8cc32b3e3a6f9` (integration, tree `69ef0948d293c81f6eb81f608d3812d6c32eab72`) | whole workspace, private target, then `write_lock_cross_process` 20 more times with the in-child lock wait measured | fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 182 targets, 3535 passed, 0 failed, 41 ignored (workspace phase only); the 20 extra loop runs of `write_lock_cross_process` add 20 result lines and 100 passes, 20/20 pass, `unrelated_config_files_do_not_contend` total elapsed 3.4 to 4.9 ms, in-child lock wait 131 to 261 us; the 500 ms bound is unchanged |
| `ent-fault-1.out` | `12eeacf` (integration) | `cargo test -p libra-governor-daemon --test enterprise_admission` | 47 passed, 0 failed, including `transport_and_framing_faults_deny_journal_in_doubt_and_trip_the_circuit` |
| `p11-journey-11.results.json`, `p11-journey-11.out` | tree `a948893a25ad17fc92bc0c9550c213fc14fed4fb`, journey head `a87b34b` (integration `4d70201` + harness + S9) | golden journey S1 to S9, one binary, sha256 `38c86aa9...bd5e` identical at start and end of every scenario | 9 PASS, 0 FAIL, 0 NOT_RUN, driver exit 0. Supersedes `p11-journey-10` |
| `ent-integ-12.out` | `21f2c5a3b1b5ca02b1ed14507e1ba56dd6949f29` (integration, tree `a30354f757b5c08e64a5d4d9af3928c786a4846c`) | whole workspace, private target, fresh-exec probes | workspace phase: fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 181 targets, 3533 passed (3 more than `ent-integ-11`: the section 5 end-to-end tests), 0 failed, 40 ignored. Diagnostic repeat of `write_lock_cross_process`: 4 of 5 repeats passed, 1 failed `unrelated_config_files_do_not_contend` at 848 ms against its 500 ms bound while the probe read 0.001 to 0.002 s; baseline of the same operation on the same binary is 4 ms (60 of 60). Recorded in `ENT-INTEG-7-LOCK-TEST.md`; second occurrence in about 25 runs; nothing loosened |
| `ent-integ-11.out` | `c532ab8d3580d5d93d03b85a3ff4e38fc53b7348` (integration, tree `b86c08a0f6f9eaed9659ce27272311eaf0f8a719`) | whole workspace, private target, fresh-exec probes | superseded by `ent-integ-12`; fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 181 targets, 3530 passed, 0 failed, 40 ignored; the strengthened tests (no-spawn proofs, exact `describe_failed`, installation-id absence, report flattening, expiry settle `local_expiry`/`usage_known=false`) all ok; `write_lock_cross_process` 5 more times, 5/5 pass; probes 0.001 to 0.002 s |
| `ent-integ-10.out` | `ffbf88a287445af56115ab9a666d0f5f05f472d8` (integration, tree `a5aa2639f782e57d8914c8f136ca56bf96e38792`) | whole workspace, private target, fresh-exec probes | superseded by `ent-integ-11`; fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 181 targets, 3530 passed, 0 failed, 40 ignored (4 more than `ent-integ-8`: the rotation-recovery test, two symlink-walk tests and the symlink-loop test, all ok); `write_lock_cross_process` 5 more times, 5/5 pass; probes 0.001 to 0.002 s |
| `ent-integ-8.out` | `905df2cee08df91aa4569a452377a561180ea616` (integration, tree `7d6a2a44f573c860e8d0f72b8bc8a4507489cf98`) | whole workspace, private target, fresh-exec probes | superseded by `ent-integ-10`; fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 181 targets, 3526 passed, 0 failed, 40 ignored; then `write_lock_cross_process` 5 more times, 5/5 pass; probes 0.001 to 0.002 s |
| `ent-integ-7.out` | `905df2c` (same tree) | whole workspace, no probe | one timing test failed: `write_lock_cross_process::unrelated_config_files_do_not_contend` (5.016 s against a 500 ms bound), fmt/clippy/compile 0. NOT_REPRODUCED in `ent-integ-8` (5 repeats, healthy probes); cause unproven, nothing loosened (`ENT-INTEG-7-LOCK-TEST.md`) |
| `ent-integ-5.out` | `e5ff5dd` (integration, tree `4fcc7b0efd5ea58598405f11bc58092606aadaab`) | whole workspace, private target | superseded by `ent-integ-8`; fmt 0, clippy `-D warnings` 0, compile 0, tests 0: 181 targets, 3526 passed, 0 failed, 40 ignored; both `pacing` source guards and `launch_run kill_dash_signal…` pass |
| `ent-integ-4.out` | `3166ba5` | whole workspace | FAIL (2 targets): the `pacing` source guards matched P7's `Pacing` type name. Fixed by the rename `96b026f` (behavior unchanged); superseded by `ent-integ-5.out` |
| `p11-journey-10.results.json`, `p11-journey-10.out` | tree `ea76f262531339900952b7dc2d4be32fae9003f2`, journey head `e93b3e7` (integration `21f2c5a` + hardened harness) | golden journey S1 to S8, one binary, sha256 `b56b746081cf...1756` identical at start and end of every scenario | Scenarios 8 PASS, 0 FAIL, 0 NOT_RUN, driver exit 0 |
| `p11-journey-9.results.json`, `p11-journey-9.out` | tree `55f1a50b353581983e344c8342f4300407ffa769`, journey head `c94c308` (integration `c532ab8` + hardened harness) | golden journey S1 to S8, one binary, sha256 `b5a0b96a406c...81be` identical at start and end of every scenario | superseded by `p11-journey-10`; scenarios 8 PASS, 0 FAIL, 0 NOT_RUN, 93 recorded checks, driver exit 0 |
| `p11-journey-8.results.json`, `p11-journey-8.out` | tree `edac24adb390e2c00ee50413c67d042e5bdc7f78`, journey head `391b9b5` (integration `ffbf88a` + hardened harness) | golden journey S1 to S8, one binary, sha256 `970c03f538ba...03c3` identical at start and end of every scenario | superseded by `p11-journey-9`; scenarios 8 PASS, 0 FAIL, 0 NOT_RUN, 93 recorded checks, driver exit 0 |
| `p11-journey-6.results.json`, `p11-journey-6.out` | tree `f5f683b8371c1cf732c25c86082b55fad02be943`, journey head `314f570` (integration `905df2c` + hardened harness) | golden journey S1 to S8, one binary, sha256 `2e7d8340ba77dba90cefe340c62c35d8a43236e9504fb544174e00dfcc44dc8e` identical at start and end of every scenario | superseded by `p11-journey-8`; scenarios 8 PASS, 0 FAIL, 0 NOT_RUN, driver exit 0 |
| `p11-journey-4.results.json`, `p11-journey-4.out` | tree `244329b19d7408bc7c725f103828968e7d735524`, journey head `dd5af2e` (integration `e5ff5dd` + hardened harness) | golden journey S1 to S8, one binary, sha256 `13abfdd8f96b648e3612e558912eb822f8522d39a50c7fffc77e36ea39087a13` identical at start and end of every scenario | superseded by `p11-journey-6`; scenarios 8 PASS, 0 FAIL, 93 recorded checks, driver exit 0. Run after an independent harness review (d271c9f) led to stronger checks (call-count proof of no re-send in S3, hook exit code in S5, JSON-only admit classification, Codex lane must be admitted) |
| `p11-journey-3.results.json`, `p11-journey-3.out` | tree `e5bc8d54` = integration `e5ff5dd` + journey harness, head `d271c9f` | golden journey S1 to S8, one binary, sha256 `93d043291b4f71d932d47201b4affd505ba61451b35960f33f48a9818fa18f6e` identical at start and end of every scenario | 8 PASS, 0 FAIL, 93 checks, exit 0; before the harness hardening, superseded by `p11-journey-4` |
| `p11-journey-2.results.json` | tree `45a00212` (`1c1316b`, before the `pacing` rename) | same journey | 8 PASS, 0 FAIL, exit 0; superseded by `p11-journey-3` |
| `p11-journey.results.json`, `p11-journey.out` | tree `3c3c330` = integration `02b6613` + journey harness (branch `v0.0.5/HORO-2570/test/enterprise_golden_journey`) | golden journey S1 to S8, one binary, sha256 `f2b97cd5ec63dbf0f64b2f9dbc3a859b3e47bf8e6f5248d34cd5537ad6f6a8a2` identical at start and end of every scenario | Scenarios 8 PASS, 0 FAIL, 93 recorded checks (the results file lists 93, not 103). The driver exited 1 because of a summary-writer bug (fixed in `4813ba9`); a clean-exit rerun passed (`p11-journey-2`, `p11-journey-3`) |
| `ent-integ-1.out` | `b340bec` | workspace | FAIL (fmt 1, clippy 101, compile 101: broken merged test file). Historical; repaired in `8a627ed`, superseded by `ent-integ-3.out` |
| `p6-fix-verify.out`, `p6-fix-verify-2.out`, `p7-verify-2.out`, `p8-verify.out`, `p9-verify.out` | `3963a64`, `ee3fa7b`, `e8da120`, `881f864`, `f14f7f3` | per-slice branches (earlier heads) | each fmt 0, clippy 0, tests exit 0; superseded by the `02b6613` run |
| `ENT-VERIFY-3-SUMMARY.md`, `ENT-341-DIAGNOSIS.md` | old P3/P4/P6 heads; #341 | baseline and diagnosis | Not pass candidates; kept as records |
| `HOSTED-CI-STATE-2026-11-21.md` | PRs #341 to #347 | hosted CI | No workflow ran: org Actions budget is 0 with `prevent_further_usage`, allowance exhausted after 2026-11-16 |

Journey scenarios: S1 pool and approvals (register, measured approve, `test` =
describe + balance only); S2 two daemons, one USD 500 pool, 64 concurrent
admits; S3 settle, charge and over-settle reach the authority once; S4 crash
mid-reserve, `get` then `release`, never replay; S5 lease lapse carried, spend
counted once; S6 fail closed on every authority and connector fault, with
breaker, status, doctor and statusline; S7 block removal and re-add, rotation
refused then allowed; S8 upgrade and rollback on one binary, local path and
Codex lane unaffected. **Not covered by the journey:** settle `seq` amend (the
daemon never sends a second `seq` in v0.0.5) and a release mirror outside
in-doubt recovery.

## Slices and PRs

P3 #344, P4 #345, P6 #346, P7 to P9 #347 (open, stacked); #341, #342, #343
open. The sample connector (#343) is not in this tree. Independent code review:
P3, P4, P6, P7, P8 and P9 each passed at their slice heads, and a delta review
read the final-round commits at the integration head (row 9c: PASS where a verdict is on
record, NOT_VERIFIED for the rest; no single review read the whole integration diff).

## Requirement matrix

| # | Owner requirement | Evidence pointer | Status |
|---|---|---|---|
| 1 | One USD 500 pool shared across installations; concurrent admission never exceeds it at the authority | `enterprise_admission::concurrent_installations_never_over_reserve_one_500_dollar_pool` ok in `ent-integ-12.out` at `21f2c5a`; journey S2 (two daemons, 64 concurrent admits) PASS | PASS (at `21f2c5a`; journey `p11-journey-10`, tree `ea76f262`) |
| 2 | Limit, spent, remaining, window, version, age, freshness in `shared-budget status`, JSON, statusline and `doctor`; none spawns the connector | `enterprise_status.rs`, `doctor_cmd::tests::*` and `shared_budget_view` tests in `ent-integ-12.out`; journey S6 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 3 | Turn starts only after an authority grant; settle, charge, release reach the authority at least once, applied once | `enterprise_admission::{a_new_hold_is_granted_by_the_authority_and_journalled_acked, settled_and_released_holds_are_mirrored_exactly_once, a_post_hoc_charge_is_mirrored_once_under_its_own_id}` and `crates/ledger/tests/enterprise_ops.rs` in `ent-integ-12.out`; journey S3 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 4a | Digest drift fails closed | `corporate_budget_cli::a_connector_change_after_approval_is_drift_and_fails_closed`, `enterprise_status::connector_drift_after_approval_fails_without_running_it`, `verify_fails_closed_on_drift_and_when_not_approved` in `ent-integ-12.out` | PASS (at `21f2c5a`) |
| 4b | Connector upgrade and rollback with no Core rebuild | Journey S8 PASS with one binary, sha256 unchanged, clean driver exit | PASS (`p11-journey-10`, tree `ea76f262`, exit 0; earlier `p11-journey-2`/`-3` also exit 0) |
| 5 | Unauthorized and wrong-pool rejection; modified connector is drift; loaders reject each other's files | `enterprise_admission::{a_response_for_the_wrong_pool_is_not_trusted, an_unapproved_registration_denies_config_invalid_without_a_connector_call}`, `crates/corporate-budget/tests/{binding,registration}.rs` in `ent-integ-12.out`; journey S6 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 6 | Outage denies closed, opens the circuit, keeps an acked hold admitted, reconciler drains after recovery | `enterprise_admission::{an_unavailable_authority_fails_closed_and_the_circuit_denies_before_journalling, an_open_circuit_leaves_the_old_hold_in_service, check_admits_only_a_lane_the_authority_acknowledged}`, tick unit tests in `ent-integ-12.out`; journey S6 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 7a | No double charge on retries, restart, in-doubt, lease lapse | `enterprise_admission::{a_lost_answer_is_recovered_by_get_then_release_exactly_once, a_crash_between_the_journal_and_the_connector_call_recovers_exactly_once, a_lease_that_elapses_in_a_running_daemon_expires_the_hold_never_releases_it, a_superseded_expiry_is_mirrored_as_a_local_expiry_settle_never_a_release}` in `ent-integ-12.out`; journey S4, S5 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 7b | Settle `seq` amend and a release mirror outside recovery | Ledger rules are unit-tested; the daemon never sends a second `seq`; the journey does not cover either | NOT_RUN end to end |
| 8a | Codex stays on the local path with the block | `enterprise_admission::a_codex_lane_stays_local_and_never_reaches_the_authority` in `ent-integ-12.out`; journey S8 | PASS (`21f2c5a`; journey `p11-journey-10`) |
| 8b | `doctor` raises an Error for the Codex marker plus `enterprise` | `doctor_cmd::tests::the_codex_marker_with_an_enterprise_block_is_an_error` ok in `ent-integ-12.out` (id `enterprise_codex_unsupported`) | PASS (at `21f2c5a`) |
| 8c | `egress_static_guard` and `metered_pool_no_production_feed` unloosened | Both files are unchanged from the base (`42537c4`) and both ran green inside `ent-integ-12.out`. They were not extended for the connector | PASS (unloosened); extension NOT_RUN |
| 8d | Local path byte-identical goldens (wire and ledger) with no block | Wire: `crates/protocol/tests/local_wire_goldens.rs` pins 15 sample messages (requests, outcomes, status) to the exact bytes captured on the base `42537c4`; the same bytes are produced at the integration head (`ent-integ-14.out`). Ledger: no byte golden; the schema change is the additive migration 25, covered by its own test, and the unchanged local ledger tests pass; S8 shows the local path unaffected behaviourally | PASS (wire); ledger byte-identity NOT_VERIFIED, so the row is not fully PASS |
| 9a | Integration run at the integration head | `ent-integ-14.out` at `4d70201` (whole workspace, exit 0; earlier `ent-integ-12.out` at `21f2c5a`) | PASS (local run, not hosted CI) |
| 9b | Hosted CI | `HOSTED-CI-STATE-2026-11-21.md`: no run; Actions budget 0 | CI_UNAVAILABLE_EXTERNAL (not `CI_PASS`) |
| 9c | Independent review of the final heads | Reviews, none Critical/High: P3 `06765d2`, P4 `1f02284`, P6 `330a1cc` (markers on #344, #345, #346); a delta review of the final-round commits (`REVIEW-DELTA-e5ff5dd.md`); a whole-diff review of #347 at `e5ff5dd`; a review of the status/doctor commits `d60e8d3`, `c0e43c0` at `905df2c`; three full-area reviews at `905df2c` of what the whole-diff review had not read (`crates/ledger/src/enterprise_ops.rs` in full; `crates/cli/src/corporate_budget_cmd.rs` in full with the corporate-budget library; the bodies of the enterprise CLI, daemon, doctor, status and tick tests); a review of the fixes those raised, `b7c6926`, `b090cfb`, `ffbf88a`, at `ffbf88a` (PASS, 5 Low); a review of the test-hardening commit `c532ab8` at `c532ab8` (PASS, 2 Low); a review of the section 5 end-to-end tests `21f2c5a` at `21f2c5a` (PASS, 3 Low, 4 Info); the harness (#348) at `d271c9f` and its hardening at `dd5af2e`; the documents (#349) at `fada707`, `1be7630` and a check of `0aa9e87` | PASS for the reviews listed. Not fully read: `crates/corporate-budget/src/client.rs` (breaker and tests) and `wire.rs` beyond the id type, `docs/adr/0027` beyond cited lines, and the daemon's own spawn path. NOT_VERIFIED: the P7, P8 and P9 slice-review reports (cited in the marker on #347, not stored as files) and the documents at the latest head |
| 9d | Open findings carried to release review | Medium, not fixed: the directory-permission trust check runs in the CLI (approve, verify, test, show) and not at the daemon's spawn, which re-measures digests before every spawn but not directory modes; `register` reuses the state directory's installation id, so a clone must run `rotate-installation-id`, which first drains owed ops under the id it shares with the original; the fake authority does not validate installation, lane or basis fields and keys idempotency on the request id alone. Contract section 5 rows still without an end-to-end test: the section 9 balance renewal and the doctor alarm for `conflict`. Closed in `12eeacf` (47/47 in `ent-fault-1.out`, whole workspace in `ent-integ-14.out`): garbage, trailing, over-cap and echo-mismatch output, `crash_before_apply` and timeout each deny, leave one in-doubt op and no acked op, and trip the circuit. Closed: the test-strength gaps closed in `c532ab8` (no-spawn proofs, installation-id absence, report flattening and cap, exact `describe_failed`, expiry settle `local_expiry` and `usage_known=false`), and the section 5 denial rows (`not_authorized`, `pool_closed`, `amount_too_large`, `request_fenced`), error rows (`unauthenticated`, `not_authorized`, `conflict`, `invalid`, `incompatible`) and the partial grant, covered end to end in `21f2c5a`. Low, tracked: the report-cap bound is global rather than per line; one test assumes `register` never spawns the connector; the section 5 error-code test asserts the second admit's reason only weakly and does not check the other journal states. Pre-existing flaky test: `write_lock_cross_process::unrelated_config_files_do_not_contend` failed three times in about 45 runs (5.016 s, 848 ms and 854.82 ms against a 500 ms bound; 4 ms baseline), tracked as HORO-2594, evidence in `ENT-INTEG-7-LOCK-TEST.md`. The bound is unchanged. The test now reports the child's own lock wait; the same-head rerun at `4d70201` passed 20/20 (total 3.4 to 4.9 ms, lock wait 131 to 261 us). Cause NOT_VERIFIED. Hosted CI will run it | DEFERRED (recorded; not PASS) |

## HORO-2570 acceptance criteria 1 to 10 (E1)

| E1 | Criterion (short) | Rows | Status |
|---|---|---|---|
| 1 | Grant before hold; denial or failure denies; no local-only or unlimited fallback | 1, 3, 6 | PASS (rows 1, 3, 6) |
| 2 | Capability separate from quota observation; static guard extended | 5, 8c | Separation PASS; guard extension NOT_RUN |
| 3 | Every response checked against the approved binding; mismatch fails closed | 5 | PASS |
| 4 | Settle, charge, release via durable journal, across restart and outage | 3, 7a | PASS (seq amend NOT_RUN, row 7b) |
| 5 | In-doubt reserves resolved by `get` then `release` | 7a | PASS |
| 6 | Two installations, one USD 500 pool, through the real CLI and daemon | 1 | PASS (journey S2) |
| 7 | Upgrade and rollback on the same Core binary; drift fails closed | 4a, 4b | PASS |
| 8 | Status, JSON, statusline, doctor show the figures; none spawns the connector | 2 | PASS |
| 9 | No block: Claude Code and Codex unchanged | 8a, 8d | Codex PASS; wire goldens PASS, ledger byte-identity NOT_VERIFIED |
| 10 | Docs, sample and fake authority, walkthrough, egress inventory; release text uses only the label | below | see below |

## Documentation deliverables (E1 criterion 10)

| Item | Status |
|---|---|
| ADR-0027, contract, schemas | present on the base (merged, #340) |
| Operator guide, this matrix, release notes | NOT_VERIFIED (operator guide re-checked against the code by reading at `21f2c5a`; the documents were independently reviewed at `fada707` (text of `e5ff5dd`) and the later edits at `1be7630` (see row 9c); no review of any later head is recorded) |
| Runnable sample connector for operators | DEFERRED (#343 open, not in this tree; `crates/daemon/tests/fixtures/fake_authority.py` is test-only) |
| `walkthrough.md`, `conformance.md` | NOT_RUN (not written) |
| `docs/egress-inventory.md` row for the connector | NOT_RUN |

## Other evidence R11 requires

| Evidence | Status |
|---|---|
| Fail-closed table tests (outage, timeout, malformed, wrong pool, unauthorized, stale, unavailable, digest drift) | PASS: tests in `ent-integ-12.out` and journey S6 |
| Sample authority passes the contract conformance items | NOT_RUN (the fake does not implement conflict on differing content, `local_expiry` handling or hinted-charge window attribution) |
| Golden-journey log with its SHA | PASS (`p11-journey-11.results.json`, tree `a948893a`, 9 scenarios, exit 0) |
| Upgrade and rollback transcript with the unchanged binary sha256 | PASS (S8 records sha256 `38c86aa9...bd5e`; the whole run uses one binary) |
| Admit p50 and p95 latency on the release Mac | Evidence recorded, no threshold: journey S9, 100 sequential admits through the one-shot stdio runner against a loopback fake authority on macOS 27.0.1 arm64: p50 77.1 ms, p95 92.2 ms, max 100.3 ms, mean 80.9 ms (`p11-journey-11.results.json`). A fake authority is not a real connector, so these figures describe Libra's own spawn and framing cost only |
| Release text uses only the label and carries the not-covered list | NOT_VERIFIED (draft: [release notes](../release-candidate-v0.0.5-enterprise-notes.md)) |

## Not covered (not a pass, not claimed)

Codex lanes, gateway mode, gauge-only enforcement, signed responses, token or
request units, HTTP transport, multiple pools, a hard cap. **Real-customer
validation** (real auth and principal-to-pool membership, window and reset
semantics, settle basis against billed USD, latency under load, `spent_other`,
data-handling approval, a real installed host) is `DEFERRED`: not a v0.0.5 code
gate and not claimed.
