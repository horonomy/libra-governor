# Local dashboard evidence (Libra v0.0.6, HORO-2822)

**All data is SYNTHETIC.** Real `libra-governor dashboard` binary, real loopback server, real Chrome, no mocks. Fixture tasks were created through the real daemon and hook commands on a throwaway state dir; exceptions are listed under Seeding.

## Outcome

- axe: 43 page renders, 0 serious/critical violations (0 violations of any impact).
- Network: 207 requests, all to 127.0.0.1; 0 external.
- Honesty rules: 5 PASS, 1 FAIL (literal 'bill', one negated pass-through occurrence).
- 7 defects/observations filed (D1-D7); no product code changed here.

## Binary and provenance

- Path: `/Users/bryant/.cargo/shared-target/debug/libra-governor (shared target dir; copied before use)`
- sha256: `110153eba9b7cd77a313573e01ebdfdaf001cd66a3c8f3deb98a9581f53bb173`
- Bound git SHA: not exactly bindable (`--version` prints 0.0.5 only).
- Embedded front-end bundle (index.html, index-Bo3pr8J7.css, index-CLomsCxl.js) byte-identical to crates/local-ui/assets at 19874bd and at origin/main 3d5fef7 (checked as byte subsequence of the binary).
- Binary mtime 16:48 precedes merge commit 19874bd (16:59) but follows ca7d26c (16:18); `git diff ca7d26c 19874bd -- crates Cargo.lock Cargo.toml` is empty.
- `git diff 19874bd 3d5fef7 -- crates Cargo.lock Cargo.toml web scripts/dashboard-smoke.sh docs/api` changes only a comment in crates/domain/src/gj3.rs (HORO-2830).
- Conclusion: functionally equivalent to main 3d5fef7 for the dashboard (built from the HORO-2822 dashboard_cmd tree, compiled code unchanged to main except a comment). Uncommitted local edits at build time cannot be ruled out. Debug build.

## Seeding

Real path: daemon run; hook user-prompt-submit / post-tool-use / stop with synthetic Claude Code payloads and synthetic transcript JSONL (assistant usage records); shared-budget init --monthly-usd 200 --time-zone UTC

Not the real path:
- authoritative outcome attestations (completed/failed/aborted) inserted directly with sqlite into outcome_attestations (source 'synthetic-fixture'), because no CLI route can write an authoritative outcome (D5)
- non-current-schema state: copied ledger with the schema_migrations row for version 25 deleted
- empty-ledger state: a fresh empty state dir
- budget unavailable state: daemon stopped

## Fixtures (SYNTHETIC)

- `b1..b6`: SYNTHETIC baseline: 18k/20k/22k/21k/19k/24k fresh tokens, authoritative completed (builds the local P50/P90 history)
- `ok-in-budget`: SYNTHETIC success within budget: 21k tokens, completed
- `overrun-succeeded`: SYNTHETIC overrun, succeeded: 95k vs P90 24k (class unclassified)
- `overrun-failed`: SYNTHETIC overrun, failed: 120k vs P90 95k (class avoidable)
- `abandoned`: SYNTHETIC abandoned (aborted): 12k
- `unattested`: SYNTHETIC success with no authoritative attestation: 22k
- `unknown-usage`: SYNTHETIC closed task whose Stop payload had no transcript_path: usage unknown (not evaluable)
- `open`: SYNTHETIC open task: prompt only, never stopped
- `budget-settled / budget-held-open`: SYNTHETIC tasks created after `shared-budget init --monthly-usd 200`: one settled at the flat $10 hold (transcript unverified), one open hold
- `(first probe task)`: SYNTHETIC probe task created before the other fixtures; cold start, usage unknown

## Commands

- `libra-governor daemon run`
- `libra-governor hook user-prompt-submit|post-tool-use|stop  (JSON on stdin)`
- `libra-governor shared-budget init --monthly-usd 200 --time-zone UTC`
- `libra-governor dashboard --idle-minutes 120   (stdout to a 0600 file; launch token never printed or committed)`
- `node shoot.mjs  (Playwright goto <loopback>/#t=<REDACTED>, then hash navigation; screenshot, axe, text scan)`

## Matrix

1280x800 and 390x844, light and dark. Full matrix for budget, tasks, three task receipts, metrics, sync. Reduced set for open/abandoned task, empty ledger, non-current schema, daemon unreachable. Tall pages are cropped to keep PNGs small.

| screen | instance | viewport | theme | file |
|---|---|---|---|---|
| budget | main | 1280x800 | light | budget-desktop-light.png |
| budget | main | 1280x800 | dark | budget-desktop-dark.png |
| budget | main | 390x844 | light | budget-phone-light.png |
| budget | main | 390x844 | dark | budget-phone-dark.png |
| tasks | main | 1280x800 | light | tasks-desktop-light.png |
| tasks | main | 1280x800 | dark | tasks-desktop-dark.png |
| tasks | main | 390x844 | light | tasks-phone-light.png |
| tasks | main | 390x844 | dark | tasks-phone-dark.png |
| task-ok-in-budget | main | 1280x800 | light | task-ok-in-budget-desktop-light.png |
| task-ok-in-budget | main | 1280x800 | dark | task-ok-in-budget-desktop-dark.png |
| task-ok-in-budget | main | 390x844 | light | task-ok-in-budget-phone-light.png |
| task-ok-in-budget | main | 390x844 | dark | task-ok-in-budget-phone-dark.png |
| task-overrun-failed-avoidable | main | 1280x800 | light | task-overrun-failed-avoidable-desktop-light.png |
| task-overrun-failed-avoidable | main | 1280x800 | dark | task-overrun-failed-avoidable-desktop-dark.png |
| task-overrun-failed-avoidable | main | 390x844 | light | task-overrun-failed-avoidable-phone-light.png |
| task-overrun-failed-avoidable | main | 390x844 | dark | task-overrun-failed-avoidable-phone-dark.png |
| task-unknown-usage | main | 1280x800 | light | task-unknown-usage-desktop-light.png |
| task-unknown-usage | main | 1280x800 | dark | task-unknown-usage-desktop-dark.png |
| task-unknown-usage | main | 390x844 | light | task-unknown-usage-phone-light.png |
| task-unknown-usage | main | 390x844 | dark | task-unknown-usage-phone-dark.png |
| metrics | main | 1280x800 | light | metrics-desktop-light.png |
| metrics | main | 1280x800 | dark | metrics-desktop-dark.png |
| metrics | main | 390x844 | light | metrics-phone-light.png |
| metrics | main | 390x844 | dark | metrics-phone-dark.png |
| sync | main | 1280x800 | light | sync-desktop-light.png |
| sync | main | 1280x800 | dark | sync-desktop-dark.png |
| sync | main | 390x844 | light | sync-phone-light.png |
| sync | main | 390x844 | dark | sync-phone-dark.png |
| empty-ledger-tasks | empty | 1280x800 | light | empty-ledger-tasks-desktop-light.png |
| empty-ledger-tasks | empty | 390x844 | light | empty-ledger-tasks-phone-light.png |
| empty-ledger-tasks | empty | 1280x800 | dark | empty-ledger-tasks-desktop-dark.png |
| empty-ledger-budget | empty | 1280x800 | light | (text/axe only) |
| empty-ledger-budget | empty | 390x844 | light | (text/axe only) |
| empty-ledger-budget | empty | 1280x800 | dark | (text/axe only) |
| schema-not-current-tasks | schema | 1280x800 | light | schema-not-current-tasks-desktop-light.png |
| schema-not-current-tasks | schema | 390x844 | light | schema-not-current-tasks-phone-light.png |
| schema-not-current-tasks | schema | 1280x800 | dark | schema-not-current-tasks-desktop-dark.png |
| schema-not-current-metrics | schema | 1280x800 | light | (text/axe only) |
| schema-not-current-metrics | schema | 390x844 | light | (text/axe only) |
| schema-not-current-metrics | schema | 1280x800 | dark | (text/axe only) |
| task-open | main | 1280x800 | light | task-open-desktop-light.png |
| task-abandoned | main | 1280x800 | light | task-abandoned-desktop-light.png |
| budget-daemon-unreachable | main | 1280x800 | light | budget-daemon-unreachable-desktop-light.png |

## Honesty checklist

| rule | result | evidence |
|---|---|---|
| unknown is never 0 | PASS | Tasks with null settled/held (open, unknown-usage) render 'unknown' with an 'unknown' basis badge; no '0 tokens' or 'Settled 0' string on any captured page; GJ3 for an open task reads 'unknown, not zero'. |
| amount basis labels | PASS | Budget: cap/settled/available carry 'list-price equivalent'; held carries 'held, not spent' (UI wording for reservation_hold); tasks carry 'estimate P90', 'tokens', 'unknown'. Note: UI never prints the literal words 'reservation hold'. |
| no hard-cap claim | PASS | 'hard cap' appears only inside the server pass-through coverage text as a negation ('there is no gateway hard cap ... is not built'); guarantee shown as 'Admission-bounded (cooperative)'. Spend outside Libra is stated as not limited. |
| whole word 'bill' absent | FAIL (literal) | One occurrence per Budget page: 'never a provider bill or quota' inside a data-passthrough node (daemon text, crates/cli/src/shared_budget_view.rs:13,52). It is a negation and the repo's own e2e honesty spec exempts pass-through nodes, but the literal rule is not met in the rendered DOM. Filed as defect D3 for an owner decision. |
| ratios show numerator/denominator | PASS | Metrics: 'On budget 6 of 11 met - Denominator = met (6) + not met (5)', 'On time 12 of 13 met', overruns '1 of 5', '4 of 5', '0 of 5'. |
| not_evaluable shown as excluded | PASS | '3 tasks excluded as not evaluable'; overrun 'Not evaluable 3 - Reported separately and not part of the total above'. |

## Console

One message per page load: `Note that 'script-src' was not explicitly set, so 'default-src' is used as a fallback.` (D6).

## Defects

| id | severity | finding | where |
|---|---|---|---|
| D1 | low | Sync page tells the user to run `libra-governor sync preview --json`, which is not a subcommand of this binary (prints 'unknown or missing subcommand'). Likely a forward reference to HORO-2902 (unmerged). | `web/apps/local-dashboard/src/features/sync/SyncScreen.tsx:97` |
| D2 | info | Task drill-down has no admission, replan or receipt detail; the page says so explicitly ('not part of the libra.local-dashboard.v1 task view'). A replanning screen therefore cannot be evidenced from this build. | `web/apps/local-dashboard/src/features/tasks/TaskDetailScreen.tsx:84` |
| D3 | low | Literal 'bill' appears once on Budget (negated, pass-through). See honesty table. | `crates/cli/src/shared_budget_view.rs:13,52` |
| D4 | medium | 'Rational' overrun is unreachable on any real ledger: loop_detected is hard-coded false, post_hoc_regret and unauthorized_boundary_crossing are None, so a successful overrun is always 'unclassified'. Metrics showed Rational 0 of 5 with 4 unclassified. Documented gap, but it means the class is never evidenced end to end. | `crates/cli/src/dashboard_model.rs:335-346 (loop_detected at :343); crates/domain/src/gj3.rs:87-106` |
| D5 | medium | Succeeded/failed/abandoned need an authoritative attestation, but the only CLI route (`outcome record`) is hard-wired non-authoritative, so with real CLI/daemon commands every task renders 'Outcome not attested'. This evidence run therefore inserted authoritative rows directly into outcome_attestations (see fixture honesty note). | `crates/cli/src/outcome_cmd.rs:70; crates/cli/src/dashboard_model.rs:224-231` |
| D6 | low | Chrome logs one console error per page load: "Note that 'script-src' was not explicitly set, so 'default-src' is used as a fallback." Cosmetic; CSP has no explicit script-src. | `crates/local-ui/src/http.rs:31` |
| D7 | info | Per-task held amount and per-task guarantee are always 'unknown' (documented gaps). Admission P90 is derived from all history including overruns, so one overrun inflates the next task's P90 (95,000 then 120,000 in this run); this is estimator behaviour, shown faithfully. | `crates/cli/src/dashboard_model.rs:323; :333` |

## Not done

- Hosted CI: NOT_RUN (unavailable, billing).
- Replanning/receipt screens: not part of the v1 view (D2).
- The launch token is redacted everywhere and was never committed.
