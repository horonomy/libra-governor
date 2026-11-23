# v0.0.5 release-candidate packet (Libra Governor)

Status: **not a release decision.** Nothing is tagged, published or
deployed. `READY_FOR_RELEASE=false`, `RELEASE_APPROVED=false`,
`RELEASED=false`. No v0.0.5 tag, GitHub Release or production activation
occurs without a **separate, SHA-specific founder GO**; that GO names the
exact commit, and any later merge invalidates it.

Baseline: the immutable `v0.0.4` tag (`313d26a`, Cooperative Preview). Tracking
epic: HORO-2325. **Final code SHA: `82b37e1`**
(`82b37e1a7810550b84366288de2393dd9683fb36`, the merge of #349, the last of the
nine enterprise PRs #341-#349; 2026-11-23). All code and the R3/R4/R5 evidence
below are at that SHA. The **release candidate is the `main` commit that merges
this docs-only packet**: it is expected to differ from `82b37e1` only under
`docs/` (an expectation until the tree comparison is recorded). The
candidate SHA is recorded in the sealed evidence bundle, together with a tree
comparison outside `docs/` and an R3 re-run on it; it is not written here
because it cannot be known before the merge. The founder's SHA-specific GO, if
given, names that recorded SHA, and any later merge invalidates it.

Earlier code history: `95e090d` (#300, 2026-11-02) was the `main` after the last
pre-enterprise code PR and `15c94e8` carries the last real-provider evidence
(see Acceptance state); both are superseded as candidates by `82b37e1`. The
enterprise scope (R11, HORO-2570) was added by the owner on 2026-11-16.

Facts below come from the release-evidence directory
(`PHASE0-RECONCILIATION.md`, `CAMPAIGN-CHECKPOINT.md`,
`PENDING-VALIDATION-QUEUE.md`, `ACCEPTANCE-MATRIX.md`) and Jira; anything not
yet known is marked as open. No result is claimed that was not executed.

## Scope

v0.0.5 is a planned increment on v0.0.4: reliable Codex integration, truthful
shared-budget accounting, and safety/recovery hardening, with accepted Claude
Code behavior preserved. It remains a **Cooperative Preview**; the
admission-bounded (not hard-cap) model of
[ADR-0026](adr/0026-local-monthly-shared-budget.md) is unchanged.

In scope (approved by the 2026-10-29 founder directive and the 2026-10-31
"Option 1" confirmation, recorded in HORO-2325; plus the enterprise shared budget
added by the owner on 2026-11-16). Merge state: the pre-enterprise rows below were
merged by 2026-11-04 (code `main` then `95e090d`; code PRs after the 2026-10-31
list are #294, #295, #296, #297 and #300; #296, #297 are tests). Every pre-enterprise PR below had an exact-head independent AI review
(reviewer id `claude-independent-agent`, run id and findings in the PR's
`OWNER-MERGE-REVIEW` comment), required hosted checks and SonarCloud green, and
a runner-gated merge commit verified in a separate call. **The nine enterprise
PRs (#341-#349) did not go through that path**: see the Enterprise row and the
R1/R2 deviations in Acceptance state.

| Area | Ticket | State |
|---|---|---|
| Codex source verification (C0) | HORO-2280 | **Merged** (#264, `fe14978`). Docs only: source-derived at Codex 0.160/0.163/0.164/0.165, nothing executed, no real Codex host run |
| Provider lanes, protocol v24 to v25 (C1) | HORO-2281 | **Merged** (#265 `b851381`; ADR follow-up #267 `a1ba476`). Lane isolation only |
| Turn-scoped Codex settle (C2) | HORO-2282 | **Merged** (prerequisites #269 `86bb341`, characterization #270 `96607de`, `settle_codex_turn` #277 `c0f46ad`). Dark, marker-gated |
| Codex admit/settle hook wiring (C3) | HORO-2283 | **Merged** (#279 `af2ee20`). Dark; `PROTOCOL_VERSION` stays 25 |
| Orphan recovery and true-up (C4) | HORO-2284 | **Merged** (#278 `5a3ba7b`). Dark; never refunds |
| Status/doctor Codex reporting (C5) | HORO-2285 | **Merged** (#280 `ed4a0a3`). Reporting only |
| Hardening from the v0.0.4 audit | HORO-2303 | **Merged**: state-dir symlink chmod refusal (#254 `9e5036c`), Claude reinstall from another path repoints our hooks (#272 `2ca0526`), hand-quoted hook recognised as ours (#274 `060970f`), FIFO transcript pin (#273 `99e394f`), Stop-without-agent pin (#275 `a2a7f13`), statusline id-absence pin (#276 `d509f71`). Found by QA preflight and fixed after the first candidate: Codex reinstall no longer adds a second hook group, and the shared hook-ownership predicate no longer treats wrapped user commands (`env X=1 ...`, `cd && ...`, pipelines, `nohup`, `sudo`) as ours (#288 `819b558`, three independent review rounds). Remaining items: see Known limitations |
| Codex negative rollout counters | HORO-2325 | **Merged** (#291 `f9746b7`): found by independent dynamic QA (defect D-1): a rollout with negative token counters booked 0 cents; it now books the flat hold like every other unmeasurable turn. Codex turn-scoped reader only; Claude path, protocol and goldens untouched |
| Renamed-binary install refusal | HORO-2349 | **Merged** (#294 `9cb0fec`): `adapter install` is not covered; wording corrections from the same QA |
| Measured-settlement ceiling | HORO-2350 | **Merged** (#295 `5386e24`): a measured figure above ten times the monthly cap (never below $1,000) settles at its hold, unmeasured; the exact boundary is pinned by #297 `99d60e8`, with three mutation checks killed |
| QA-4 orphan-recovery tests | HORO-2325 | **Merged** (#296 `381e5cf`): 15 tests; an independent review round removed two vacuous tests |
| Non-object hook payload | HORO-2197 | **Merged** (#300 `95e090d`, the final code change): a non-object payload normalizes to the identity-free event instead of an error; the four hook callers skip on a missing session, so no hook newly blocks or admits |
| Packet, notes and result docs | HORO-2325 | **Merged**, docs only: #298 and #299 (v0.0.4 corrections, v0.0.3 session), #301, #302, #303 (frozen notes `docs/release-notes/v0.0.5.md`), #304 and the packet refresh that follows them |
| Export capacity label | HORO-2293 | **Merged** (#271 `04e41fa`). Labels the field; does not fix the stale value |
| Test pins for the C4/C5 review follow-ups | HORO-2340 | **Merged** (#281 `ac5538b`): 16-hold orphan cap, newest-only true-up, C5 label tests. The other HORO-2340 review follow-ups stay open (Known limitations) |
| SonarCloud findings behind the main gate | HORO-2325 | **Merged**: shell guards (#283 `df5f9c3`), linear-time site link scanners (#282 `ee866e5`), required-nullable pins with justified suppressions (#284 `2441ef1`). No wire or deserialization behavior changed |
| Stop-summary golden flake | HORO-2343 | **Merged** (#287 `5705734`) |
| README, version, label | HORO-2325 | **Merged**: README describes the Codex opt-in (#285 `7c57000`); workspace version 0.0.5 so `scripts/check-release-tag.sh v0.0.5` can pass (#286 `62ef7a1`); accounting-boundary label no longer names a release (#289 `bd510d8`) |
| Enterprise provided shared company budget (R11) | HORO-2570 | **Merged** (all nine PRs as merge commits with two parents: #341 `ca8ec3e`, #342 `5ab6ade`, #343 `0e21513`, #344 `8451639`, #345 `d21a0f1`, #346 `10abdcc`, #347 `c7e3042`, #348 `07be39d`, #349 `82b37e1`). Guarantee label `admission-bounded-cooperative-authority-reserved`, a cooperative preview and not a hard cap; opt-in through an `enterprise` block, off without it; Codex and gateway mode not covered. Each head had an independent `OWNER-MERGE-REVIEW` (verdict PASS, blocking 0). Per-criterion evidence: [`acceptance/ACCEPTANCE-ENTERPRISE.md`](acceptance/ACCEPTANCE-ENTERPRISE.md); release text: [`release-candidate-v0.0.5-enterprise-notes.md`](release-candidate-v0.0.5-enterprise-notes.md). The #343 sample connector has 51 Python tests, all passing at `82b37e1` (a regex-anchoring fix landed in #343 at `1e975ad`; HORO-2603 tracks two Mediums, both DEFERRED: the #342 expired-hold scan cost, and no hosted CI job for the Python tests) |
| Pool/account identity integrity | HORO-2191 | Not started; not in this release |
| Gateway truncated-stream under-count | HORO-2286 | Not reproduced, not started; not in this release |

C2 to C5 acceptance criteria are mapped to named tests in the evidence file
`ACCEPTANCE-C2-C5.md`; all passed in a full workspace run at tree `82cd9a1`
(2957/2957), an earlier measurement kept as history. The run at the final code
SHA `82b37e1` is in the Acceptance state table below.

## Dark by default (off; not enabled by this release)

- **Codex budget enforcement (C2 to C5, built, off by default).** Codex
  admission, settlement, recovery and true-up run only when the shared budget
  file **and** the marker `<state_dir>/shared-budget.codex` both exist (a
  symlink does not count; the marker is checked on every call). Without the
  marker the **shared budget** is untouched: the Codex hooks send no
  shared-budget admission or settlement, the daemon answers shared-budget
  Codex requests `not_configured`, and the shared-budget tables do not change.
  The pre-existing v0.0.4 task-preflight and receipt behaviour is **not**
  changed by v0.0.5 and still runs without the marker: the prompt hook prints
  the preflight `additionalContext`, `Stop` writes an Estimate-vs-Actual
  receipt to stderr, and the non-budget task ledger tables (tasks, plans,
  contracts, contract_criteria, reservations, resource_accounts,
  session_preflights, session_tasks, task_budgets, receipts) gain rows. This
  was observed identical on v0.0.4 and v0.0.5 in independent QA (QA-1 SF-H,
  QA-3 SF-H-diff). The shared-budget claim is evidenced by named tests
  (shared-budget table fingerprint before/after, `not_configured` answers, the
  retained pre-existing Codex hook test, Claude golden-byte tests); see
  `ACCEPTANCE-C2-C5.md`. It is **not** a claim that disabled behavior is
  byte-identical to v0.0.4 beyond the cases where a test compares bytes.
  Enabling it is a separate founder decision. Codex hooks also only run after
  the operator trusts them in Codex's `/hooks`; an untrusted hook leaves an
  enrolled install silently ungated, and `doctor` says so.
- **S11 gateway per-request cap (HORO-2273 to 2279).** Dark engineering only;
  no gateway enforcement is on by default and none is enabled by this release.
- Enabling either is a separate founder decision with its own packet.

## Not claimed

- No strict or hard monthly cap; admission-bounded and cooperative only, with
  in-turn overshoot possible (ADR-0026).
- No Codex budget enforcement, and no claim that Codex subagent cost is
  covered (no attribution evidence).
- Enterprise shared budget (R11) is a cooperative preview, not a hard cap, and
  carries only the label `admission-bounded-cooperative-authority-reserved`.
  Codex and gateway mode are not covered by it; real-customer validation is
  DEFERRED and not claimed. See the enterprise notes for the full list.
- No OpenAI gateway, no new network egress, no new credential custody, no
  remote upload.
- No real-provider evidence at `82b37e1` (the A73, C7-Claude and C7-Codex rechecks are NOT_RUN there; see Acceptance state): all executed evidence is test-owned (synthetic
  inputs or a fake upstream). Provider billing, quota and latency accuracy are
  **not verified**. Codex support is verified **by source reading only**
  (Codex 0.160, 0.163, 0.164, 0.165 tags); **no Codex runtime verification
  exists**. The installed Codex build was matched to its tag by version string
  only.
- No protection against an active same-user adversarial agent (ADR-0026 trust
  boundary).
- Platform support is unchanged from v0.0.4: Apple Silicon (aarch64) macOS only.
  The release workflow builds one target, `aarch64-apple-darwin`; hosted CI also
  builds and tests on ubuntu and macOS runners, which is test coverage and not a
  support statement. A clean-machine install of this build was not repeated for
  v0.0.5.
- Turns that Codex interrupts or aborts write no usage record; that spend is an
  undetectable under-count and is not covered (pinned by tests as a known
  limit).
- Codex subagents are neither admitted nor settled (known gap).
- Codex has no mid-turn hold renewal here: a turn longer than the 1 h hold
  expires and is settled late by orphan recovery on partial measurement.
- Codex turns are priced from the pinned OpenAI list prices (standard tier,
  short context; `pricing-2026-11-static-v5`, source
  <https://developers.openai.com/api/docs/pricing>, retrieved 2026-11-05) for
  gpt-6.1-sol, gpt-6.1-terra, gpt-6-sol, gpt-6-astra, gpt-6-luna and gpt-5.3-codex; a `pricing_overrides` entry takes precedence. `gpt-6.1-sol` cache writes are priced at 1.25x input ($2.50 per 1M) because the provider invoices them that way; the other listed OpenAI rows price a cache write as input, so a Codex turn on them is under-counted if OpenAI bills them a write premium too. Any other Codex model
  (including `gpt-5.6-*`) is unpriced: its turns book the flat hold,
  unmeasured, and are never trued up. Prompts above 272K input tokens are
  under-counted.
- A long-lived daemon built before C3 rejects `SettleTurn`; an enrolled install
  is then ungated until the daemon restarts. `doctor` probes for this.

## Known limitations (user-facing)

Carried forward from v0.0.4 unless a merged v0.0.5 change removes them; each
ticket-backed limit below stays open until its fix is merged and verified.

| Limitation | Tracked in |
|---|---|
| `shared-budget init --force` replaces the budget file with no backup | HORO-2338 (follow-up, hard-link fallback), HORO-2303 item 9 |
| `shared-budget export` can show the pool row capacity after the cap was raised (now labelled as the pool-row value, not fixed) | HORO-2293 |
| Review follow-ups (uncounted true-up read error, repeated hold listing, missing 16-hold-cap test, doc wording) | HORO-2340 |
| A non-required harness test (`t05b`) flaked once on a sqlite lock race; `adapter_probe` PID-marker race | HORO-2340, HORO-2341 |
| Repeat real-host flush-lag measurement not done | HORO-2246 |
| Gateway path may under-count truncated streams (dark gateway only) | HORO-2286 |
| Pool and account identity not bound to captured identity | HORO-2191 |
| Timing test `write_lock_cross_process::unrelated_config_files_do_not_contend` flaked earlier (three failures in about 45 runs); it passed in the R3 run at `82b37e1`; the 500 ms bound is unchanged | HORO-2594 |
| Enterprise: #342 expired-hold scan cost; no hosted CI job for the sample connector's Python tests (both Medium, DEFERRED) | HORO-2603 |
| Pricing-table gaps (1-hour cache tier, fast mode, geo multiplier, Haiku 5.5 tiers) are modelled since `pricing-2026-11-static-v4`; residual: an absent `speed`/`inference_geo` in usage is read as standard/global, which under-counts a workspace-default US-only or unreported fast request; Codex prompts above 272K input tokens under-counted (no long-context tier) | ADR-0026; C9 |
| Optional gateway (off by default, dark): the in-product NOT_COVERED text says gateway `governor_held` "is not built" where it means not connected to the monthly budget; pass-through mode has no local token by design (the provider adjudicates the caller's own credential). `gateway token` now serves the configured `token_path` (HORO-2363), `gateway status` reflects the real listener (HORO-2424), and `doctor` warns on a rejected gateway config (HORO-2364) | follow-up HORO-2365; not v0.0.5 acceptance items |
| The `amount_too_large` ceiling (one charge above ten times the monthly cap) applies to explicit per-charge requests and extra charges. The end-of-turn settlement of a turn's hold from measured transcript or rollout usage has a separate ceiling (HORO-2350, #295): a measured figure at or under ten times the monthly cap (never below $1,000) is booked in full; a strictly larger one is treated as implausible and the turn settles at its hold, unmeasured (`usage_implausible`, logged to `daemon.log`). A corrupt or hostile transcript can therefore still inflate the ledger by up to that ceiling in one turn (bounded, not unlimited); within the documented same-user trust boundary. Fixed in v0.0.5 for the 1e15-token case; the v0.0.4 behaviour is unchanged | HORO-2350 (wording corrections from the same QA: HORO-2349) |
| A Claude `SessionEnd` with no preceding `Stop` settles that lane's pending hold (HORO-2440): measured usage when the transcript is readable, otherwise the hold amount booked as not measured; an expired hold books measured usage only. A late `Stop` or duplicate `SessionEnd` books nothing more, and other sessions' holds are untouched. A killed host (no `SessionEnd`) still holds until `HOLD_TTL_SECS` = 3600 s | fixed by HORO-2440; was QA3-D1 / v0.0.4 erratum E7 |

## Acceptance state

Final code SHA: `82b37e1a7810550b84366288de2393dd9683fb36` (`main` after #349).
The release candidate is the `main` commit that merges this docs-only packet
(expected to differ from `82b37e1` only under `docs/`, unproven until the tree comparison is recorded); its SHA, a tree comparison
outside `docs/` and an R3 re-run on it are recorded in the sealed evidence
bundle. Per-ticket criteria are in `ACCEPTANCE-C2-C5.md` and, for R11,
`acceptance/ACCEPTANCE-ENTERPRISE.md`.

Two release criteria are **not met as written** and are stated as deviations:

- **R1 NOT MET through the owner-merge gate.** All nine enterprise PRs
  (#341-#349) are merged as merge commits, but hosted CI could not run (GitHub
  Actions has been stopped org-wide since 2026-11-16, org budget 0), so the
  owner explicitly authorized a one-window admin merge with `enforce_admins`
  temporarily off (restored and verified against a saved snapshot, read-back 2026-11-23T02:41Z, `ent-jobs/protection-restore-readback-2026-11-23.txt`, hash match; window
  2026-11-23 01:53Z-02:20Z), merges pinned to the reviewed heads, GitHub spend
  zero (`ent-jobs/github-spend-readback-2026-11-23.txt`: org budgets all 0 with
  `prevent_further_usage`, usage net 0, only Actions storage rows). Each head had an independent `OWNER-MERGE-REVIEW` at the exact head
  (PASS, blocking 0). This is a deviation recorded for the founder, not a
  satisfied R1.
- **R2 (hosted CI) NOT RUN** on `82b37e1` or on the candidate:
  `CI_UNAVAILABLE_EXTERNAL`, never `CI_PASS`; that label classifies the outcome and
  is not a verified cause (the org budget of 0 is consistent with it; GitHub gives
  no message when no run is created, see `ent-jobs/ENT-341-REJECTION-DIAGNOSIS-2026-11-23.md`;
  PRs #344-#349 were also stacked on non-main bases, which `ci.yml`/`codeql.yml`
  `pull_request` triggers for `main` or `release/**` would not have matched even
  with budget). The local-equivalent R3 run below
  stands in as `LOCAL_EQUIVALENT_PASS`, which is not a hosted-CI result. The
  two-principal harness and SonarCloud were not run on `82b37e1`.

| Gate | State at the final code `82b37e1` |
|---|---|
| R3 candidate integration check, final code SHA | **LOCAL_EQUIVALENT_PASS** on a clean detached checkout of `82b37e1` with a private target directory, 2026-11-23: `cargo fmt --all -- --check` rc 0; `cargo clippy --workspace --all-targets -j 4 -- -D warnings` rc 0; `cargo nextest run --workspace -j 4 --no-fail-fast` rc 0, 3552 run, 3552 passed, 42 skipped, 0 failed. Two tests are flagged leaky (`launch_run` `ac4_sigterm_to_the_wrapper_never_reaches_a_decoy_or_an_escapee` and `ac5_a_process_started_outside_the_wrapper_is_never_governed`); their test and source are unchanged since v0.0.4 and they deliberately spawn escapees. Evidence: `libra-release-evidence/v0.0.5-20261029/final-82b37e1/r3.out`. The R3 re-run on the candidate commit itself is recorded in the sealed evidence |
| R4 Claude Code behavior | **PASS (local)** at `82b37e1`: `local_wire_goldens` and 15 Claude hook/golden tests pass (`final-82b37e1/r4r5-named.txt`) |
| R5 Codex and S11 off by default | **PASS (local)** at `82b37e1`: `shared_budget_codex`, `shared_budget_core`, `doctor_codex_golden` and `doctor_codex_enrolled` named tests pass, including `without_the_marker_every_codex_settle_is_not_configured_and_writes_zero_rows` and `removing_the_marker_after_enabling_returns_settlement_to_inert` (same file). Gateway default-off on the `82b37e1` release binary: **PASS** (no `config.json`, no listener on port 18941, `gateway status` not running: "no gateway is configured (DaemonConfig.gateway is None)"; binary sha256 `ef5cff518d4b038afd320e931a32659e505ba22e4da184ce039da9d153e223b7`, `libra-governor 0.0.5`, built `cargo build --release --locked -p libra-governor-cli`; `final-82b37e1/build_and_off.out`) |
| Real-provider rechecks A73, C7-Claude, C7-Codex on `82b37e1` | **NOT_RUN**: they make billable API calls and the current owner instruction is zero new spend. The last real-provider evidence is on `15c94e8` and is **carried forward** only for behavior the diff does not touch. The enterprise diff touches daemon, CLI and ledger; the no-`enterprise` local path is shown by the byte-identical wire goldens and the ledger-effects golden in R3, not by a provider run. Not a PASS |
| Earlier candidate check, history | At `9c963e3` (code tree = `95e090d`), 2026-11-04: fmt rc 0, clippy rc 0, nextest 3011 run, 3011 passed (2 leaky), 40 skipped, rc 0. Release-profile QA build of `95e090d`: sha256 `fb200421240dccc8260c34a2afb92e94d8d1dc2ddc8bda3c2c6b4c02af8c396b` (a local QA build, not the release artifact). Superseded by the `82b37e1` row above. Earlier history kept: a first full run on that commit took 14.8 h with 29 fixture-deadline failures that passed on a targeted rerun; the clean rerun was the result of record |
| Hosted CI required checks, history at the earlier code `95e090d` only (`cargo fmt`, `cargo clippy`, `cargo build & test` ubuntu and macos, `Analyze` actions/python/rust) | **success** on main `97beb36` (docs-only over `9c963e3`, code tree = `95e090d`), read back 2026-11-04 09:13 CST, together with the `CI` and `CodeQL` workflows and the SonarCloud gate; also success on `95e090d` and `9c963e3` (workflow runs listed in the same log). **No hosted run exists for `82b37e1`** (R2 NOT RUN, see above) |
| Two-principal harness, history at `95e090d` only, NOT_RUN at `82b37e1` (disposable container; the 28 container-only tests the local run skips) | **success** on the #300 PR head `bd740a6` (check-run list in `CANDIDATE-GATE-final-clean.log`; its tree is identical to `95e090d`: `git rev-parse bd740a6^{tree}` equals `95e090d^{tree}`), where the harness job runs as a PR check with both trusted-principal feature builds; it does not run on push to `main`. Earlier dispatches on `819b558` and `6bf668f` also succeeded |
| SonarCloud quality gate on `main` (history through `bd510d8`/`6bf668f`; not re-read at `82b37e1`, NOT_VERIFIED there) | Was **FAIL** at `fe14978` (`new_security_rating` C, `new_reliability_rating` D). Cause established from the SonarCloud analysis history: the analysis at `b851381` (#265) was the first to analyze Rust at all (per-language lines of code: no Rust before, 149,120 after; quality profile "Sonar way comprehensive (rust)" first applied), so 11 older new-code issues surfaced at once; no repository or workflow change caused it. Findings were classified and fixed, not waived: shell S7688 x3 and python S8786 x2 were real and are fixed (#283, #282); rust S9334 x5 and S2612 are false positives with evidence (required-but-nullable fields fixed by `host-capability-snapshot.schema.json`, a mandated 0644 mode per ADR-0019) and are pinned by tests with justified `NOSONAR` (#284). The new-code definition was not changed and no issue was accepted. Gate on `main` read **OK** at `bd510d8` with all five new-code conditions OK; re-read after the `f9746b7` and `6bf668f` analyses: **OK**, all five new-code conditions OK. SonarCloud still lists 128 open issues on `main` in total; the gate conditions are OK with them open. Among them are 11 pre-existing new-code findings (GitHub Actions rules in `phase0-ci.yml`/`ci.yml`, two float comparisons in `experiments/phase0/src/phase0/runner.py`, created 2026-09-17), ticketed as HORO-2344, and older maintainability findings (for example cognitive-complexity and redundant-closure rules), some on code added by v0.0.5 PRs; those are not triaged individually and are not a v0.0.5 release criterion |
| Independent code review | Every merged v0.0.5 PR, including each enterprise PR #341-#349, has an exact-head `OWNER-MERGE-REVIEW` record (enterprise heads: verdict PASS, blocking 0); no Critical/High open. Reviews were static AI reviews (`claude-independent-agent`), not human reviews |
| Independent product QA, provider-free, history at `f9746b7`..`95e090d`, not re-run on `82b37e1` (dynamic, executors who did not write the candidate, tests or preflight) | **DONE against the pinned binaries, with three executors**: QA-1 (operator journey, docs-versus-behaviour, privacy sweep, migration over v0.0.4-written hooks, hand-quoted and wrapped commands): re-run at `f9746b7` gave 38 PASS (36 plus E16b and E21c, newly runnable), 2 FAIL, 4 NOT RUN, plus 5 added cases all PASS; both FAILs were documentation wording (Codex hooks without the marker, and `doctor --verify-trust` visible in `--help`), since corrected in #292; no Critical or High defect, and the remaining findings are Low and not fixed in this candidate (for example a no-op reinstall still writes a backup file, a broken-pipe panic on `install | head`, a protocol-skew hook message says "daemon unreachable"), tracked in HORO-2349; QA-2 (adversarial hooks and rollouts, lane isolation, multi-session restart, 238-cent arithmetic): found D-1, fixed in #291 and re-verified (10 negative-counter cases book the flat hold; no regressions); re-run result 6 PASS, 1 FAIL, 1 NOT RUN: the FAIL is D-2 (Low, unchanged: Codex Stop writes the execution receipt block to stderr, documented), and orphan recovery after the 3600 s hold TTL was not run (no clock injection); QA-3 (Claude differential against the published v0.0.4 binary): 13 rows plus the Codex negative-counter cases, zero unexpected differences (QA-3 rated the missing settlement ceiling High; it is identical on v0.0.4, disclosed and tracked in HORO-2350). Results: `qa/results/QA1-QA3`, matrix `qa/ACCEPTANCE-TO-EVIDENCE-MATRIX.md`, pins in the matrix. Developer tests and static reviews are separate columns there and never stand in for these runs |
| Independent product QA, real host (Codex and Claude Code), history at `95e090d`, **not re-run on `82b37e1`** (carried forward, NOT_RUN there) | **Codex: run, partial.** On codex-cli 0.163.0 in an isolated QA home with the final artifact (code `95e090d`): hooks trusted and verified (3 of 3); an enrolled turn is admitted, executes and is settled from measured rollout usage; Codex honours the block decision at admission; a resumed session keeps its ids and each turn is booked once; untrusted hooks are skipped silently with the ledger unchanged; the final artifact was smoke-run. Claude Code (C6): one real turn each with the final artifact and with the published v0.0.4 binary, same prompt and model, hooks installed into an isolated settings file: identical hook set (six hooks and the statusline), identical Stop and SessionEnd settlement shape, held 0 after the turn; the booked cents differed (6 against 4) only because of the model's prompt-cache split, and both match the pinned pricing table with round-up. Not verified: interrupt, compact and fork id stability; Codex subagents (documented gap); Claude Code statusline rendering, subagents and `/compact` on a real host; agreement of Libra cents with a provider bill or published prices (stand-in rates were used). Evidence is in the release-evidence directory (`qa/results/REALHOST-C-codex.md`) |
| Protocol v25 compatibility statement | Daemon and CLI must come from the same release; a v24 daemon rejects a request carrying `provider`, and a pre-C3 v25 daemon rejects `SettleTurn` (an enrolled install is then ungated until the daemon restarts; `doctor` probes this) |
| Jira Fix Version and Goal for v0.0.5 | Fix Version (HORO id 10356) and Goal (CBLPCRLM-72, linked to epic HORO-2325) were created 2026-11-16 and read back (R8 per `docs/release-procedure-v0.0.5.md`); the Fix Version stays unreleased until the founder's SHA-specific GO. Per-child dispositions at `82b37e1` are not re-read in this pass (NOT_VERIFIED) |
| Open dependency PRs (#187 to #195, #260 to #262) | None required for v0.0.5 (`DEPENDENCY-DISPOSITION.md`); #192 to #195 change the release workflow actions and are deliberately not in this release |
| Golden journey at `82b37e1` | **PASS**: nine scenarios S1 to S9 all PASS, driver exit 0, one debug binary sha256 `12ba5caf7c80381cb1eb40ab0c06c7e6218d79b031fdc9dc1c1feb750f41f27b` before, after and in every scenario (`final-82b37e1/journey.out`, `journey.results.json`). Admit latency evidence from that run (no threshold; debug build, python fake authority over loopback): p50 86.5 ms, p95 96.3 ms, max 117.3 ms, mean 84.9 ms over 100 admits |
| Sample connector Python suite at `82b37e1` | **PASS**: `python3 -I -m unittest discover -s examples/corporate-budget-connector` ran 51 tests, OK (`final-82b37e1/sample-python-tests.out`) |
| Founder SHA-specific GO | NOT GIVEN |

### Open decisions

1. **Jira reconciliation (R8).** Fix Version and Goal exist (see the table); the
   per-child dispositions and evidence comments for the final SHA are to be
   confirmed.
2. **Real-host independent product QA (a baseline requirement, not an R-criterion).** Run at `95e090d` for Codex and for one Claude Code differential turn against v0.0.4 (see the QA row above); not repeated on `82b37e1` (zero-spend instruction). The remaining not-verified items are listed in the notes.
   Additional open items: the R1 and R2 deviations above, the NOT_RUN provider rechecks, and HORO-2603.
3. **Pre-existing behaviour (HORO-2350), disclosed, not changed:** a Claude
   `SessionEnd` without a `Stop` left its hold until it expired (Medium, fail-safe; fixed by HORO-2440, see the known-limitations table). The per-charge ceiling on measured settlement was fixed in #295.
4. **Founder SHA-specific GO.** Not given; tagging, publication and deployment stay gated.

## Release notes

Two files hold the release text. The pre-enterprise body is
[`release-notes/v0.0.5.md`](release-notes/v0.0.5.md) (frozen earlier; the release
workflow publishes `docs/release-notes/<tag>.md` as the first Release body and
fails closed) with its working copy
[`release-candidate-v0.0.5-notes.md`](release-candidate-v0.0.5-notes.md). The
enterprise section (R11(g)) is
[`release-candidate-v0.0.5-enterprise-notes.md`](release-candidate-v0.0.5-enterprise-notes.md);
**it is not yet part of `docs/release-notes/v0.0.5.md`**, and moving it there is
a separate step that waits for the founder's decision on the final SHA. There is
no CHANGELOG file in this repository.

What the release workflow requires of that file (`.github/workflows/release.yml`,
job `create-release`, step "require the approved release-notes body"): it must exist,
be non-empty and under 100000 bytes, and contain each of nine literal, case-sensitive
markers (`grep -qF`): `not a hard spending cap`, `Admission-bounded (cooperative)`,
`In-turn overshoot`, `Codex is not gated`, `never your provider bill`,
`Accounting boundary`, `Fail-open behaviour`, `over-accounted by approximately 5x`,
`NOT a security boundary`. The draft is built from the approved v0.0.4 wording; the
only disclosure rewritten is the Codex one (now "Codex is not gated by default", with the
opt-in explained), and disclosure 5 now names opted-in Codex turns. All nine markers were
checked present in the draft with the same `grep -qF` test the workflow uses.

Fields that cannot exist before the final freeze: the candidate SHA (recorded in the sealed evidence) and
the artifact checksum (both recorded in the Release at publication; the checksum is
produced by the release workflow when the tag is built, and bit-for-bit reproducibility
is not claimed), and the independent product QA result line (`QA_RESULT_AT_FREEZE`).

Freeze procedure (after the founder names a SHA): `git mv`/copy the draft to
`docs/release-notes/v0.0.5.md`, replace `QA_RESULT_AT_FREEZE` with the recorded QA
verdict, re-run the nine-marker check, and confirm `scripts/check-release-tag.sh v0.0.5`
passes against the workspace version. Do not tag until the founder GO.

## Rollback

Unchanged in mechanism from v0.0.4: the budget is opt-in and file-driven.
- To turn Codex accounting off, delete the marker `<state-dir>/shared-budget.codex`;
  the daemon and the hooks re-check it on every call, so settlement and admission
  return to inert immediately (covered by named tests).
- To turn the whole budget off, delete `shared-budget.json` (the daemon re-reads
  it on every decision). `libra-governor uninstall` removes Libra's hooks.
- To turn the enterprise shared budget off, remove the `enterprise` block from
  `shared-budget.json` (the pool then falls back to the local cap; `doctor`
  reports it and spend booked meanwhile is not mirrored). A connector upgrade or
  rollback needs re-approval and no Core rebuild; see the operator guide.
- A mixed install of v0.0.4 and v0.0.5 components is not supported: reinstall
  both binaries from the same release. A v24 daemon rejects any request carrying
  `provider`; a v25 daemon built before the Codex hooks rejects `SettleTurn`.
- Rollback of a published artifact is not evidenced.
