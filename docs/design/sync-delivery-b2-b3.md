# Metadata sync delivery and operator surface: B2/B3 design note (HORO-2902)

Status: design note, **no code**. It narrows [ADR-0028](../adr/0028-local-dashboard-and-metadata-sync.md)
D4/D6/D9 for the delivery (B2) and CLI (B3) slices and lists the decisions the ADR
leaves open. Where this note and the ADR differ, the ADR stands until an owner
amends it; each difference is flagged under "Open decisions". B1 (outbox, state
machine, record type) is in `crates/ledger/src/sync_outbox.rs` and
`crates/domain/src/sync_record.rs`.

## 1. Where delivery runs

`crates/daemon/src/sync_tick.rs`, a bounded background task of the daemon
process, off the socket accept loop and off the admission path. It calls
`crates/sync-client` **in process**. The tick opens its own `LedgerStore`
connection (one per thread, per the ledger's concurrency model), so a slow or
failing delivery cannot hold the admission connection.

Decision D-1 (approved): the client is an **in-process library** called by the
tick. ADR-0028 D6 and `docs/egress-inventory.md` row 18 currently say the tick
exchanges `SyncLease`/`SyncAck` with the client over the daemon's Unix socket
with a `PROTOCOL_VERSION` bump; that cannot be reconciled with D4's single entry
point and buys nothing inside one process. There are no `SyncLease`/`SyncAck`
messages and no `PROTOCOL_VERSION` bump. B2 amends ADR D6 and row 18 in the same
change.

Bounds: one batch in flight; one tick at a time; connect timeout, request
timeout and response-size cap (constants below); never holds a ledger write
transaction across network I/O. If the daemon is not running nothing is sent
(outage = local Governor fully authoritative).

## 2. Crate boundary and egress changes

- New crate `crates/sync-client`: the only new network code. Reuses the
  gateway's reviewed stack (`hyper`, `hyper-util` client, `hyper-rustls` with
  `webpki-roots`, `ring`, `tokio`); no new client or TLS family. Proxying is
  disabled in construction.
- Guard (`crates/cli/tests/egress_static_guard.rs`), per D4.6: `sync-client` is
  added to `DEP_ALLOWLIST` (same feature set as `gateway`) **and**
  `SOURCE_ALLOWLIST`; the client entry point is added to `ENTRY_POINTS` and
  allowlisted only in `crates/daemon/src/sync_tick.rs`; `daemon` may depend on
  `sync-client` (extend `GATEWAY_EXTENSION_DEPENDENTS`-style rule so only
  `daemon` and `cli` link it). `local-ui` stays out of `SOURCE_ALLOWLIST` and
  gains no client; its existing assertion on `hyper` features is unchanged.
- `docs/egress-inventory.md`: row 18 changes from "Planned, not implemented" to
  implemented, with the in-process wording of D-1, the pinned-host and
  deny-list rules of section 4 and the pinning tests as the evidence column;
  "Still planned (sync lane)" under "Guard changes" is replaced by the delivered
  list; the bottom line becomes "two opt-in network clients" (D7). The same
  change updates README ("no telemetry, update check, or upload" at ~597-614 and
  ~745; "No cross-machine sync or telemetry"), ADR-0026 (~911), and `doctor`'s
  telemetry finding, as D7 requires.

## 3. Batching, lease and outbox columns

B1's `sync_outbox` (`batch_id`, `batch_records_digest`, `attempts`) and
`sync_state` (`consecutive_failures`, `next_retry_at`, `last_ack_at`,
`batch_conflict_count`, `record_conflict_count`, `duplicate_acked_count`) carry
all delivery state; B2 needs no schema bump.

1. **Select**: in state `active`, no `next_retry_at` in the future. If rows with
   a `batch_id` exist (an unacknowledged lease) resume that batch **unchanged**;
   otherwise take the oldest <= 100 rows with `batch_id IS NULL`, ordered by
   `seq`. Never an empty batch.
2. **Persist before send**: in one transaction assign a new UUID `batch_id` to
   the selected rows and store `batch_records_digest` (SHA-256 of the canonical
   JSON array of the stored payloads, the control plane's replay digest). The
   `records` bytes are the stored `payload` strings, joined, so a retry is
   byte-identical. `sent_at` and `sync_gap` are rebuilt per attempt (the replay
   digest covers `records` only).
3. **Digest guard**: a row whose `field_set_digest` differs from the approved
   one is never sent (B1 already dead-letters such rows at re-approval).
4. **Ack**: delete acknowledged rows, advance `last_ack_at`, reset
   `consecutive_failures`/`next_retry_at`, and subtract the sent `sync_gap.count`
   from `gap_count` (losses during flight stay counted); `gap_since` is cleared
   only when the count reaches zero (D-6).
5. **Row cap**: rows with a `batch_id` are leased and are not dropped by the
   cap (B1 behaviour); a stuck lease can hold the outbox above the cap, so the
   tick surfaces the over-cap count in `sync status`.
6. Body size: a batch is also capped by bytes (constant below) by sending fewer
   records; the control plane answers `422` for an oversize body.

## 4. Transport and destination rules (D6, restated as test targets)

- HTTPS only; plaintext only to loopback and only behind an explicit test-only
  flag that is not reachable from the CLI. Host pinned at enrolment; any `3xx`
  is a failed delivery (`redirect_refused`); `HTTP_PROXY`, `HTTPS_PROXY`,
  `ALL_PROXY`, `NO_PROXY` (either case) ignored.
- **Resolved-address deny-list at every connect**: resolve, check every
  address, then connect to the **checked socket address itself** (a custom
  connector; TLS still verifies the pinned hostname). Refused (reason
  `destination_refused`): loopback (unless the test flag), unspecified,
  link-local (`169.254.0.0/16`, `fe80::/10`, including `169.254.169.254`),
  private (`10/8`, `172.16/12`, `192.168/16`, `fc00::/7`), CGNAT
  (`100.64/10`), multicast, broadcast, reserved, documentation
  (`2001:db8::/32`), NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`), Teredo
  (`2001::/32`), and IPv4-mapped/compatible forms; any IPv4 embedded in an IPv6
  address is extracted and re-checked. `--allow-private-network` (recorded in
  the approval, shown by `sync status`) lifts only the private and CGNAT ranges,
  never link-local or metadata.
- Pinning tests (named in the egress inventory) cover each range, the embedded
  IPv4 forms, redirect refusal, proxy-env independence, and the
  resolve-then-connect pin against a DNS answer that changes.

## 5. Delivery constants (my proposals; the ADR gives only the 15-minute ceiling)

| Constant | Value | Note |
|---|---|---|
| Batch size | 1..=100 records | ADR, schema and control plane |
| Backoff base / factor / cap | 5 s / 2 / 15 min | same as the enterprise ops journal (`BACKOFF_BASE_SECS`, `BACKOFF_CAP_SECS`) |
| Jitter | uniform in [0.5, 1.0] of the computed delay | ADR says "with jitter" |
| `Retry-After` | honoured, clamped to the 15 min ceiling | ADR |
| Tick period when idle | 30 s | no work, no network |
| Connect / total request timeout | 10 s / 30 s | proposal |
| Response size cap | 256 KiB | the response is at most ~100 small results |
| Request body cap | 512 KiB | control plane `INGEST_MAX_BODY_BYTES_DEFAULT` is 1 MiB (`libra_cp/limits.py`, overridable by settings); 100 records are about 100 KiB, so the cap is a safety margin, not a limit in practice. A deployment that lowers the setting below this must be told to keep it at or above 512 KiB (D-5) |
| 409 re-batch before pause | 3 consecutive | ADR |

## 6. Response handling (ADR D9, with control-plane wording)

Endpoint `POST /v1/ingest/batches` (control-plane `docs/api/ingest.md`);
`Authorization: Bearer <credential>`; body is the canonical-JSON batch.

| Response | Action |
|---|---|
| 200, record `accepted` | delete row |
| 200, record `duplicate` | delete row; `duplicate_acked_count` + 1 |
| 200, record `rejected` (any reason) | dead-letter with the server reason code only; add to next `sync_gap` delta; never retried |
| 200, record `conflict` (`record_conflict`) | dead-letter `record_conflict`; `record_conflict_count` + 1; integrity warning in `sync status` |
| 200 with a result count or `index` mismatch | treat as `unexpected_response`: pause (a client or server bug) |
| 409 `batch_conflict` | keep rows; clear their `batch_id`; the next attempt re-batches under a **fresh** `batch_id`; `batch_conflict_count` + 1; after 3 consecutive 409s pause `batch_conflict` |
| 422 `schema_version_unsupported` / `field_set_digest_rejected` | keep rows; pause with that reason |
| 422 any other code (`envelope_invalid`, `records_count_invalid`, `sync_gap_invalid`, `synthetic_*`, body too large) | keep rows; pause `unexpected_response` with the server code as detail |
| 401 | pause `credential_rejected` |
| 403 | pause `installation_mismatch` |
| 429, 5xx, timeout | keep rows; backoff with jitter; `consecutive_failures` + 1; see D-4 for 500 |
| DNS/TLS/connection failure, offline | same backoff; reason `network_unreachable` |
| `3xx`; resolved address refused | pause `redirect_refused` / `destination_refused` |
| any other 4xx | pause `unexpected_response` |

"Pause" is `sync_pause_delivery(reason)` (state `paused_delivery`); only
`sync resume` (after the operator fixed the cause) returns to `active`. Paused
or not, a task closed meanwhile is counted in `sync_gap`. No response, error or
outage ever blocks, delays or changes admission.

## 7. B3: CLI and dashboard wiring

CLI argv (ADR D6 names, **not** the brief's `enable`/`flush`):

```
libra-governor sync enroll --endpoint <https-url> --installation-id <uuid>
                           --credential-stdin [--ca-file <path>] [--allow-private-network]
libra-governor sync approve --expect <field_set_digest>
libra-governor sync status [--json]
libra-governor sync preview --json
libra-governor sync pause | resume | disable
```

- `enroll` reads the credential from stdin only, writes it to a `0600` file in
  the `0700` state directory (path: `<state_dir>/sync/credential`, **D-7**),
  generates a **fresh** 32-byte salt from the OS RNG on every enrol (B1 refuses
  re-enrol until `disable`, which clears the salt), and never prints or logs the
  credential. `--installation-id` is required to be a UUID the operator was
  given by the endpoint (the schema calls it a random enrolment-time UUID).
- `approve --expect <digest>` prints nothing secret; it compares to this
  build's `field_set_digest()` and passes the approval inputs to
  `LedgerStore::sync_approve`: the **stable** local pool id
  `metered:local-budget/monthly` (the budget's real pool id,
  `metered:local-budget/monthly-YYYY-MM`, is month-scoped, so the CLI must strip
  the period suffix and never pass the month id; `LOCAL_BUDGET_OWNER` in
  `crates/domain/src/shared_pool.rs`) and the canonical JSON bytes of the policy
  file (keys sorted, no whitespace, via `sync_record::canonical_json`). The
  ledger derives the opaque `pool_id` and `policy_fingerprint` with the
  installation salt, which never leaves the ledger (D-2, implemented in B1).
- `status` shows: state, pause reason, endpoint host only, approved vs build
  digest, `outbox_pending`, `dead_lettered` by reason, `sync_gap` count and
  since (rendered as unknown coverage, never zero), `last_ack_at`,
  `next_retry_at`, `consecutive_failures`, `batch_conflict`, `record_conflict`,
  `allow_private_network`. Never the credential, salt, or full endpoint path.
- `preview --json` prints exactly the next batch from the same serializer the
  tick uses (`sync_outbox_payloads` + envelope), with `sent_at` and a
  placeholder `batch_id` clearly marked as not persisted.
- Dashboard `sync_status` (currently a hardcoded stub in
  `crates/cli/src/dashboard_model.rs`) reads `LedgerStore::sync_state()` and the
  counts through the read-only handle; the fields map one-to-one onto the
  existing stub keys. The read-only open already refuses a non-latest schema.
  It shows the endpoint host only.

## Decisions (engineering-level, approved by the coordinator) and remaining flags

- **D-1** In-process client; no socket messages; no `PROTOCOL_VERSION` bump; ADR
  D6 and row 18 amended in B2.
- **D-2** Implemented in B1 (`SyncApproval { local_pool_id, canonical_policy,
  member_alias, pricing_version }`): the ledger computes both HMACs. Pool id is
  the stable `metered:local-budget/monthly`; policy bytes are the canonical JSON
  of the policy file.
- **D-3** The Governor has no test mode and never sends `synthetic`. The hybrid
  e2e uses a real (non-synthetic) test tenant on an isolated control plane.
- **D-4** Back off on `500 ingest_failed` and `503 ingest_busy`; never
  auto-pause on them; surface the detail code in `sync status`.
- **D-5** Request body cap 512 KiB, below the control plane's 1 MiB default
  (section 5). Timeouts are still proposals.
- **D-6** After a partial ack `gap_since` stays at the earliest loss.
- **D-7** The credential lives at `<state_dir>/sync/credential` (`0600`, in the
  `0700` state directory), provisioned from stdin only. **Flag (no control-plane
  change needed):** the control plane's `libra-cp installation create` mints the
  installation id and a one-time credential by default, and also accepts
  `--installation-id <uuid>` to pin the id of an existing Governor
  (`libra_cp/cli.py`). `sync enroll --installation-id` (ADR D6) takes the id as
  an input, so both orders work: control plane mints and the operator passes
  both values to `sync enroll`; or the Governor mints a UUID first (the schema
  says "random UUID generated at enrolment") and the operator pins it at
  `installation create`. Because `sync enroll` needs the credential, the
  Governor-first order needs a way to obtain a UUID before enrolment (for
  example a `sync new-installation-id` helper that prints a v4 UUID). Decision
  still open: add that helper or document the control-plane-first order only.
- **D-8** `sync status` states that delivery happens only while the daemon runs.

## Outcome provenance and late attestation (HORO-2904)

A record is queued when the task's receipt is recorded. An authoritative
outcome attested **after** the receipt that changes the task's resolved outcome
class queues the next revision from the same transaction (ADR-0028 D6). The
guarantee and replan budget in force at receipt time are persisted with the
task's latest revision (migration 28); a task without them queues nothing and
is counted in `sync_gap`, as is a paused sync. A task that never entered sync
is not back-filled, and an unverified or duplicate attestation never queues a
revision.

The outcome of a task resolves like receipt promotion (ADR-0017): scoped to the
latest receipt's contract revision, claims for another revision are ignored,
and authoritative claims that disagree resolve to `unattested`, never to the
most recent claim. Only a `provider` or `governor_local` attestation is
authoritative. The local dashboard task detail shows the resolution as a closed
enum (`attested`, `unattested` or `conflict`, plus the source kind when
attested); the sync record carries only the resulting outcome class and no
provenance, so its field set is unchanged.

What stays unattested on a default single-user build:

- `outcome record` stores an unverified claim, and an unverified claim is never
  authoritative, so a task's outcome stays `unattested` unless a
  separate-principal outcome provider attests it (ADR-0017).
- Loop detection, post-hoc regret and boundary crossing are not recorded by the
  ledger and stay unknown in the GJ3 inputs.
- `rational` needs a successful outcome and a known absence of an unauthorised
  boundary crossing. The first needs an attestation this build does not have
  and the second is never recorded, so `rational` stays unreachable on such an
  install.

## B2/B3 acceptance items from the static review (L2, L3, L4, L6)

- **L2 unbounded tables:** `sync_dead_letter` and `sync_task_revisions` have no
  cap. B2 must bound dead letters (oldest dropped and counted in `sync_gap`) and
  decide a retention for `sync_task_revisions` rows of long-closed tasks.
- **L3 dropped rows are never re-sent:** overflow drops, dead letters and
  paused-time losses are counted in `sync_gap` only; there is no re-send path
  and none is planned. `sync status` must say so.
- **L4 best-effort gap invariant:** `sync_gap` counts one loss per event, not
  per distinct record (for example repeat receipts while paused). The control
  plane shows it as unknown coverage, never as an exact count of lost records.
- **L6 secure delete and salt:** B3 must generate the 32-byte salt from the OS
  RNG on every enrol; B2/B3 should consider `PRAGMA secure_delete` (or a
  `VACUUM` on `sync disable`) so cleared payloads and the old salt are not left
  in freed pages of the ledger file.

## Dev-only switches and who can set them (B2 review)

- `allow_loopback_dev` (plaintext to a loopback host, loopback destinations) is
  set by **no** CLI, config file or ledger path: the daemon's `SyncTickConfig`
  defaults it to `false` and only code that builds the config in a test sets
  it. B3 must not expose it to operators; if a development workflow needs it, it
  belongs behind an explicit dev-only build feature, not a runtime flag.
- `allow_private_network` is different: ADR-0028 D6 makes
  `sync enroll --allow-private-network` an explicit, operator-recorded choice
  for a corporate private endpoint (it is stored with the enrolment and shown
  by `sync status`). It lifts only private and CGNAT space; link-local, loopback
  and every cloud-metadata endpoint stay denied (`METADATA_V4`,
  `METADATA_V6_PREFIX64` in `policy.rs`, checked before any flag). Open
  decision for B3: keep it as an ordinary enrol flag (ADR text) or gate it
  behind a confirmation prompt.
- The client clamps `ClientConfig` limits to their ceilings (512 KiB request,
  256 KiB response, 10 s connect, 30 s total), so a caller can lower but never
  raise them.

## B3 as built (HORO-2912)

- Commands: `sync enroll | approve --expect <digest> | status [--json] | preview --json | pause | resume | disable --yes` (`crates/cli/src/sync_cmd.rs`, thin over the ledger state machine). The status document is shared with the dashboard (`sync_view.rs`).
- `enroll` reads the credential from stdin only, validates and stores it via the daemon's `write_credential` (`<state dir>/sync/credential`, 0600, `O_NOFOLLOW` temp file renamed into place) and rolls the enrolment back if the file cannot be written. A fresh 32-byte salt (two v4 UUIDs from the OS CSPRNG, so 244 random bits) is generated on every enrolment. The credential is validated (visible ASCII, no whitespace, at most 512 bytes) before any ledger state is touched, and a terminal on stdin is refused.
- **`--allow-private-network` needs `--confirm-private-network`** (decision recorded: an ordinary explicit flag was judged too easy to type by habit; the confirmation flag names what is being allowed and what stays refused). Neither flag exists without the other.
- `approve --expect` must equal this build's field-set digest, which `sync preview --json` and `sync status` print first-class. The policy fingerprint input is the canonical JSON of `<state dir>/shared-budget.json`; **with no shared budget file it is the fixed marker `{"shared_budget":"not_configured"}`** (open decision: whether sync should require a configured shared budget). The pool id is the stable `metered:local-budget/monthly` (the `-YYYY-MM` suffix is stripped).
- `preview --json` prints the field names (from the embedded schema), the digest, and the queued records exactly as stored (up to 100), plus the unreported `sync_gap`. Before approval nothing is queued, so `records` is empty; there is no synthetic sample.
- `disable --yes` deletes the stored credential first (idempotent), then clears the queue and dead letters; if the credential cannot be removed, state is left unchanged and the command fails. `pause`, `resume`, `approve` and `disable` never create a ledger on a fresh install. `approve` warns on stderr when no usable credential is stored.
- Not added: a `sync new-installation-id` helper (D-7 stays open); the installation UUID is passed to `enroll` (control-plane-first order).


### B3 follow-ups (not done in this slice)

- `canonical_policy` reads `shared-budget.json` unbounded and follows symlinks. Local-only and the content is only HMAC'd in the ledger, so low risk; bound the read and refuse symlinks.
- Credential `write_credential` calls `set_permissions` on the `sync/` directory, which follows a symlink if `sync` is one, and does not fsync the parent directory after the rename. Both minor (user-owned state dir).
- `fresh_salt` uses two v4 UUIDs, which is 244 random bits (12 are fixed version/variant), adequate for HMAC keying; keep the wording "OS random source" accurate or draw 32 bytes directly.
- `sync_tick::write_credential` calls `set_permissions` on the credential directory by path, which follows a symlink; and the parent directory is not fsynced after the rename.
- The monthly pool id suffix is rebuilt in `sync_cmd.rs`; the daemon's `shared_budget.rs` keeps its own private `POOL_PREFIX`. A shared domain constant would remove the duplicate.

## G0 and G1 (HORO-2936): guarantee at receipt, schema 0.2

**G0 as built (no schema change).** `LedgerStore::insert_receipt_with_sync_guarantee` takes the label as an argument (`insert_receipt` keeps `unknown`); the ledger neither derives nor upgrades it. The daemon computes it in `finalize_with_usage` with `shared_budget::running_sync_guarantee(ledger, rt, session_id, provider)`; the mapping is in ADR-0028 D10 (gateway slug only for a Claude task routed through a held gateway; `unknown` for a changed budget file, a bypassing session and any Codex task; `none` for no budget file). Tested through `running_sync_guarantee` against the real runtime and ledger (`crates/daemon/tests/shared_budget_gateway_hooks.rs`, module `sync_guarantee`). Not tested: the call inside `finalize_with_usage` itself and the `execution_owner.rs` call site (both need a full task and plan fixture); a restart between admit and finalize is undetectable. Not compiled or run here (code-only slice).

**G1 as built.** `schemas/sync/0.2/` (task-record, batch, examples, `replan-` and `exceptions-` cohorts, `validate.py` with negatives); ADR-0028 D10. `0.1` is untouched and is still what the build embeds.

Points to confirm:
- `replan.by_trigger` is nullable (the request had a plain object): with no ledger data `count` and `by_trigger` are `null` and `final_state` is `unknown`, so unknown is never 0. The schema enforces the pairing.
- `replan.count` is automatic replans only; `by_trigger.manual` counts manual replans, so the two need not agree.
- Kind enums are listed ascending and the arrays must be sorted; the order is checked by `validate.py` and must be checked by the receiver (JSON Schema cannot).
- `record_id` keeps the 0.1 UUID namespace (a record id names a revision, not a schema version).
- `unknown` replan data on real hooks sessions, and whether a Deny or ApprovalRequired task always reaches `insert_receipt`, are NOT_VERIFIED (inherited from the views design).

**G2 as built (HORO-2936).** `sync_record.rs` embeds 0.2 and adds the closed `SyncReplan` and `SyncAdmission` types (the Rust type keeps the name `SyncTaskRecordV1`); `LedgerStore::insert_receipt_with_sync_context` takes the guarantee and the running replan budget (`insert_receipt_with_sync_guarantee` delegates with no budget, which makes `replan` unknown); `enqueue_active` reads `replan_state`, `replan_events.trigger` and the initial plan's `admission_json`. Digest change: B2/B3 already had `paused_schema_change`, the `schema_changed` dead-letter at `sync approve`, and the pause inside `enqueue_active` and `sync resume`; G2 adds `sync_pause_if_schema_changed` and lets `sync_approve` accept a stale-digest approval that no tick has moved yet, called by the tick on every pass (a receipt closed before the first pass pauses through the existing enqueue path). Preview filters records of an older schema. NOT_VERIFIED here: the embedded dashboard bundle (`crates/local-ui/assets`) still contains the 0.1 literal and must be regenerated with `scripts/local-ui-assets.py generate`; the pause is not exercised through a real daemon restart.

**Files G2 (Rust emission) was expected to touch (original list).**
- `crates/domain/src/sync_record.rs`: embed `schemas/sync/0.2`, `SyncTaskRecordV2` with `replan` and `admission` closed types, new `RECORD_SCHEMA_VERSION`, digest pin test (`validate.py --print-digest`).
- `crates/ledger/src/sync_outbox.rs`: build V2 in `enqueue_active`, `facts_digest`, revision handling, digest-change pause tests.
- `crates/ledger/src/task_facts.rs` and `crates/ledger/src/dashboard.rs` (`DashboardTaskRow`/`task_rows_on`): read `replan_state`, `replan_events.trigger` and `plans.admission_json` (variant names only; never `detail`, `provider_id`, `reason`).
- `crates/sync-client/src/envelope.rs`: batch constant `libra.sync.batch/0.2` and its tests.
- `crates/domain/tests/gj3_golden.rs`: point at the 0.2 fixtures.
- `crates/cli/src/sync_cmd.rs` and `sync_view.rs`, `crates/cli/src/dashboard_model.rs` (`SYNC_SCHEMA_VERSION`): preview field list and version string.
- `web/apps/local-dashboard/src/features/sync/syncFields.ts` and `screens.test.tsx`; `docs/egress-inventory.md` row 18; `docs/api/libra-local-dashboard-v1.yaml` if the field list is documented there.
- A canary test that no detail or provider string can reach the serialized record.

**Proposal only (not added).** No further field was found necessary for the drill-down. One candidate for the forecast view is `duration_p50_ms` (the record has only the P90 duration); it would be a new schema revision and a new digest, so it should ride with the next change, not this one.
