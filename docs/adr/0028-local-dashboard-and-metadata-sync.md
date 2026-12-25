# ADR-0028: Local dashboard listener and opt-in metadata sync client (HORO-2821)

## Status

Proposed (contract only). Nothing in this ADR is implemented: it adds no
code, no crate, no CLI output and no release version. Later lanes of epic
HORO-2820 (Libra v0.0.6 hybrid governance dashboard) implement it against the
contracts committed beside it:

- [`docs/api/libra-local-dashboard-v1.yaml`](../api/libra-local-dashboard-v1.yaml)
- [`schemas/sync/0.1/`](../../schemas/sync/0.1/README.md)
- [`schemas/sync/0.2/`](../../schemas/sync/0.2/README.md) (D10)
- the planned rows in [`docs/egress-inventory.md`](../egress-inventory.md)

## Authorization (Level 3: cite, do not infer)

The founder mandate of 2026-11-30 recorded in Jira HORO-2820 explicitly
authorizes **explicit opt-in, versioned, privacy-filtered metadata sync**.
ADR-0026 ("Retention and export") deferred remote upload as "a separate,
versioned workstream"; that workstream is this one, and the mandate covers
it. Nothing broader is claimed. In particular the sync never carries
prompts, source code, tool output, secrets, file paths, repository names,
branch names, hostnames or OS user names. No agent-produced record is cited
as authority; only the Jira mandate is.

## Context

Libra today has no human-facing view beyond `shared-budget status` and the
statusline, and no way for a team to see aggregate governance metadata across
installations. v0.0.6 adds (1) a local, read-only dashboard and (2) an
optional metadata sync to a team endpoint.

Facts this ADR builds on (checked against the tree at `origin/main` 323e395):

- ADR-0026 owns the local monthly shared budget, its guarantee label
  ("admission-bounded (cooperative)", hooks mode) and its meaning of USD
  ("Libra-accounted, list-price-equivalent USD at the pinned
  `PRICING_VERSION`", never the provider's bill). Its "Egress inventory"
  section and `docs/egress-inventory.md` say exactly two crates
  (`gateway`, `extension`) may hold network code, enforced by
  `crates/cli/tests/egress_static_guard.rs`.
- ADR-0022 owns ledger freshness (`LedgerFreshness::{Fresh, Stale, Unknown}`,
  observation only, never a mutation) and ADR-0015 owns provider quota
  windows and gauge freshness. The dashboard passes both through; it does not
  recompute them.
- ADR-0023 owns the metered shared pool; its enforcement scope is
  `libra_reserved_holds_on_this_host_only`, and it has no production feed.
  The dashboard shows pool state only as reported and never implies it sees
  spend outside this host.
- ADR-0027 owns the enterprise budget connector (an operator-registered
  executable, digest-approved). The sync enrolment approval flow in this ADR
  deliberately mirrors it (`corporate-budget approve --expect <digest>`).
- ADR-0017/0019 establish that outcome authority needs a separate
  principal. Outcome-derived metrics (below) are therefore sparse on a
  single-user install and are labelled by coverage, never extrapolated.
- ADR-0003 title ("The Provider Gateway Is the Hard Enforcement Point") is
  superseded for the local budget by ADR-0026's cooperative admission. This
  ADR keeps ADR-0026's wording: **cooperative admission limits are never
  labelled hard caps** (`SHARED_BUDGET_GUARANTEE = "admission-bounded-cooperative"`,
  `crates/protocol/src/shared_budget.rs`). Only the opt-in gateway in
  `governor_held` mode, label `SHARED_BUDGET_GUARANTEE_GATEWAY =
  "gateway-reserved-modelled-worst-case"`, may speak of a hard cap, and only
  with both qualifiers ADR-0026 requires (its "Gateway mode (governor_held)"
  label block and the sentence "Do not say \"hard cap\" without both
  qualifiers", around line 1099): "modelled worst case" and "gateway-routed".
  ADR-0026 also records that this wording is proposed, not approved for README
  or release notes, so the dashboard shows the status document's string
  verbatim and adds no hard-cap prose of its own.

## Decision

### D1. Dashboard process model

- A new foreground subcommand `libra-governor dashboard` in the existing
  binary. It is **not** a daemon thread and not a service: it lives and dies
  with the terminal that started it.
- A new crate `crates/local-ui` holds HTTP routing, security middleware and
  static assets **only**. It has no ledger, daemon or domain dependency. The
  read model is a trait defined in `local-ui` and implemented in
  `crates/cli` (which already owns `shared_budget_view`).
- The implementation reads the ledger through `LedgerStore::open_read_only`
  and live posture through `shared_budget_view::fetch_status`. It never
  spawns the daemon (an unreachable daemon is reported as `daemon_unreachable`
  data, as `shared-budget status` already does), caches live posture for at
  least 2 seconds, and never writes to the ledger, state directory or
  configuration.
- It exits on Ctrl-C or after 30 minutes without a request.

### D2. Local listener defences

| Threat | Defence |
|---|---|
| Remote reachability | Bind the literal `127.0.0.1` (optionally `[::1]`); ephemeral port; never a hostname, never `0.0.0.0` |
| Other local users / browser tabs | 256-bit per-run random token; printed once as a URL with the token in the **fragment** (`#t=...`, never sent to the server or logged); on load the page moves it to `sessionStorage` and strips it from the address bar with `history.replaceState`; every `/api/*` call sends `Authorization: Bearer`; constant-time comparison; the token never appears in a path, query string or cookie |
| Static assets | `index.html` and `/assets/*` are served **without** the token (`security: []` in the OpenAPI): the browser must load the page before script can read the fragment. They contain no data; every data route is under `/api/*` and requires the token |
| DNS rebinding | `Host` header allowlist (`127.0.0.1:<port>`, `[::1]:<port>`, and `localhost:<port>` only if the listener also bound loopback); anything else, **including a missing `Host` header**, fails closed with `421` |
| Cross-site requests | `GET` and `HEAD` only; every other method `405`; no CORS headers; a foreign `Origin` is rejected `403` |
| Content injection | `Content-Security-Policy: default-src 'self'; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`; `X-Content-Type-Options: nosniff`; `Referrer-Policy: no-referrer`; API responses `Cache-Control: no-store` |
| Resource exhaustion | caps on header size, header count, request-line length, concurrent connections, and read/idle timeouts |

The token is a per-run capability, not a credential: it is generated in
memory, never persisted, and never written to the ledger or logs.

### D3. Assets

Vite output is committed under `crates/local-ui/assets/`, with a generated
`assets.rs` using `include_bytes!` and a SHA-256 per asset. There is **no
`build.rs` that runs Node**. CI-equivalent local check: rebuild the front end
and compare digests; a mismatch fails. Budget: at most 250 KB gzip in total.
The page loads no remote font, script, style or image and makes no
cross-origin request.

### D4. Egress guard changes (all planned, none made here)

1. `local-ui` is **not** added to `SOURCE_ALLOWLIST`: its source stays under
   the textual scan, so it cannot hold a client constructor or socket dial.
2. `local-ui` is added to `DEP_ALLOWLIST` only (it needs `hyper`/`tokio`
   server-side), with a new assertion that its resolved `hyper` and
   `hyper-util` features exclude `client`.
3. `ENTRY_POINTS` gains the local-ui server entry, allowlisted only in
   `crates/cli/src/dashboard_cmd.rs`.
4. `docs/egress-inventory.md` gets planned rows (listener, sync client).
5. `docs/api/libra-extension-v1.yaml` says "The daemon never opens a new
   inbound HTTP listener". That sentence is scoped to the extension surfaces
   but reads as global, and is already incomplete (the opt-in gateway binds a
   loopback listener, inventory pathway 2). It is corrected in this change set
   to scope it to extension traffic and to name the other listeners.
6. `crates/sync-client` (D6) holds a real network client, so it is added to
   **both** `DEP_ALLOWLIST` and `SOURCE_ALLOWLIST`, like `gateway`, with its
   own destination-rule tests as the pinning tests, and the entry-point
   allowlist limited to the daemon's `sync_tick.rs`.

Per the guard's own rule, changing these lists is an egress decision and
updates `docs/egress-inventory.md` and this ADR in the same change.

### D5. Accounting basis and guarantee labels

Every amount the dashboard or sync emits is `{value, unit, basis, source}`.
`basis` is a closed enum:

| basis | Meaning |
|---|---|
| `list_price_equivalent_usd` | ADR-0026 USD at the pinned `PRICING_VERSION` |
| `tokens` | token counts as reported by the host |
| `reservation_hold` | an admitted hold, not spend |
| `estimate_p50` / `estimate_p90` | estimator quantiles, not observations |
| `provider_quota_observation` | a reading from a quota source (ADR-0015) |
| `unknown` | source could not be established |
| `provider_billed` | **reserved**; no component produces it; consumers must reject it until a future ADR defines a source |

The guarantee label is passed through verbatim from
`libra.shared-budget-status.v1` (`guarantee`, `usd_meaning`,
`pricing_version`, `not_covered`). The dashboard never upgrades it. In
hooks mode the label stays "admission-bounded (cooperative)"; the words
"hard cap" appear only where the status document itself carries the gateway
`governor_held` label, and then only with ADR-0026's two qualifiers
("modelled worst case", "gateway-routed").

The sync record and the task API carry the label as a slug, mapped 1:1 from
the constants in `crates/protocol/src/shared_budget.rs` (and from the status
document's display label). The same enum is used by
`task-record.schema.json` `guarantee` and OpenAPI `Task.guarantee`:

| Status `guarantee` string (source) | Record / API slug |
|---|---|
| `admission-bounded-cooperative` (`SHARED_BUDGET_GUARANTEE`) or its display label `admission-bounded (cooperative)` | `admission_bounded_cooperative` |
| `gateway-reserved-modelled-worst-case` (`SHARED_BUDGET_GUARANTEE_GATEWAY`) | `gateway_reserved_modelled_worst_case` |
| `admission-bounded-cooperative-authority-reserved` (`SHARED_BUDGET_GUARANTEE_ENTERPRISE`, ADR-0027) | `admission_bounded_cooperative_authority_reserved` |
| no shared budget configured | `none` |
| not established | `unknown` |

An unrecognised string maps to `unknown`, never to a stronger slug. No slug
means "hard cap"; the enterprise slug is explicitly cooperative.

**Local-only fields.** `GET /api/v1/budget` embeds the status document
unchanged, and `render_json` includes `state_dir`, `config.path`, and per
executor `session_id` and `agent_id`. The dashboard is a loopback, per-run
token-protected, local view, so those are returned as-is and the OpenAPI says
so. They are **never synced**: the sync record is a separate closed type
(`task-record.schema.json`) with no path, session or agent identifier, and
`sync preview --json` prints exactly what would leave the machine. Freshness (ADR-0022 `LedgerFreshness`) and the
status `state` (`not_configured`, `daemon_unreachable`, `reported`) are
shown as-is, with explicit empty/stale/unavailable states in the API.

### D6. Metadata sync client (off by default)

- A new in-tree crate `crates/sync-client`, off by default, reusing the
  gateway's reviewed `hyper-rustls`/`webpki-roots` stack (no new TLS or HTTP
  client family).
- **Outbox.** The ledger writes a sync outbox row **in the same transaction**
  that closes or settles a task, **only in state `active`** (enrolled **and**
  operator-approved). In `not_enrolled`, `enrolled_unapproved`, `disabled`
  and both paused states no row is written, so nothing accumulates before
  approval and approval never uploads history (no backfill: only tasks
  closed after approval are sent).
  - *Pause* (`paused_by_operator`, `paused_schema_change`): stop enqueuing;
    each task closed while paused increments the `sync_gap` loss counter (a
    count and a first-loss time, no record content). Rows already queued are
    kept, subject to the row cap, and resume on `sync resume` (operator
    pause).
  - *Schema change*: the new digest differs from the approved one, so the
    state becomes `paused_schema_change`. Rows serialized under the old
    digest are never sent under a different digest; at re-approval they are
    dead-lettered with reason `schema_changed` and counted in `sync_gap`. The record is a closed Rust type
  `SyncTaskRecordV1` validated against
  `schemas/sync/0.1/task-record.schema.json` (`additionalProperties: false`
  at every level); a field not in the type cannot be serialized.
- **Delivery.** Network I/O is performed by a new `crates/daemon/src/sync_tick.rs`,
  off the socket accept loop, which calls the sync client **in process** as a
  library. *Amended by HORO-2912 (engineering decision D-1, with the design note
  `docs/design/sync-delivery-b2-b3.md`): there are no `SyncLease`/`SyncAck`
  messages and no `PROTOCOL_VERSION` bump; the earlier wording (messages over
  the daemon's Unix socket) could not be reconciled with D4's single entry
  point and added a protocol surface for no benefit inside one process.*
  Retries use capped exponential backoff, ceiling 15 minutes.
  Sync failure never blocks, delays or changes admission.
- **Backpressure.** The outbox has a row cap. On overflow the oldest rows are
  dropped and counted. Each batch carries `sync_gap` as a **per-batch delta**
  (records lost since the previous acknowledged batch: overflow, rows not
  queued while paused, dead-lettered rows, including `record_conflict` rows); `since` is non-null if and only
  if `count > 0`. The dashboard sums deltas over distinct `batch_id`s (a re-batch after a `409` uses a fresh `batch_id`, so its delta is counted once) and
  shows the total as unknown coverage, never as zero.
- **Enrolment.** `sync enroll --endpoint <https-url> --installation-id <uuid> --credential-stdin [--ca-file <path>]`.
  The credential is read from stdin only (never an argument) and stored in a
  `0600` file. The operator approves the exact field-set digest with
  `sync approve --expect <digest>` (same shape as `corporate-budget approve`).
  The digest is the SHA-256 of the canonical JSON of the whole task-record
  schema (`schemas/sync/0.1/README.md`), so any change to a field, enum,
  pattern, length, type or const alters it and **pauses sync** until
  re-approved; only `$id`, `title`, `description`, `$comment` and the
  `synthetic` fixture marker are excluded. The canonical form is: keys
  sorted, no whitespace, arrays in schema order (so `enum` order matters);
  exclusion applies to those keywords at schema level only (a property
  literally named `description` or `title` inside `properties` is NOT
  stripped); `canonical_schema` in `schemas/sync/0.1/validate.py` is the
  reference implementation. The record's `policy_fingerprint`
  is an HMAC-SHA256 keyed with an installation-local random salt (a bare hash
  of a low-entropy policy would be guessable), so it identifies a policy
  within one installation only.
- **Transport rules.**
  - HTTPS only (plaintext only to loopback and only behind an explicit
    test-only flag); the endpoint host is pinned at enrolment; redirects are
    never followed (any 3xx is a failed delivery); `HTTP_PROXY`, `HTTPS_PROXY`,
    `ALL_PROXY` and `NO_PROXY` (either case) are ignored, and the client is
    built with proxying disabled.
  - **Destination deny-list on the RESOLVED address, at every connect**, not
    just at enrolment: resolve the host, then refuse to connect (and report
    `destination_refused`) if any resolved IP is loopback (unless the
    test-only flag), unspecified, link-local (`169.254.0.0/16`, `fe80::/10`,
    which includes the cloud metadata address `169.254.169.254`), private
    (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`), CGNAT
    (`100.64.0.0/10`), multicast, broadcast or reserved, documentation
    (`2001:db8::/32`), NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`) or Teredo
    (`2001::/32`), or an IPv4-mapped or IPv4-compatible form of any of these.
    Any IPv4 address embedded in an IPv6 address (mapped, compatible, NAT64,
    6to4, Teredo) is extracted and checked against the IPv4 deny list too. The client then connects to the **checked address
    itself** (the resolved socket address is pinned for that connection; TLS
    still verifies the pinned hostname), so a second DNS answer cannot swap in
    a denied address. The check repeats on every reconnect, including after a
    DNS change.
  - An operator who needs a private-range endpoint (a corporate network) must
    say so at enrolment with an explicit `--allow-private-network` flag that
    is recorded in the approval and shown by `sync status`; link-local and
    metadata ranges are never allowable.
- **Operator surface.** `sync status`, `sync preview --json` (prints exactly
  the batch that would be sent, from the same serializer), `sync pause`, `sync resume`,
  `sync disable` (disable also clears the outbox).

> **v0.0.6 outcome-attestation note (implementation note, not a decision
> change; HORO-2904):** the receipt is still the close event that queues a
> record, but an authoritative outcome attested later that changes the task's
> resolved outcome class now queues a new revision from the transaction that
> records the attestation. The guarantee and replan budget passed in at receipt
> time are persisted with the task's latest revision for this; a task without
> them gets no revision and is counted in `sync_gap`, a paused sync counts it
> the same way, and a task that never entered sync is never back-filled. The
> outcome resolves per contract revision, and authoritative claims that
> disagree resolve to `unattested`, never to the most recent claim (ADR-0017).
> What remains unattested on a default single-user install, and why, is in
> `docs/design/sync-delivery-b2-b3.md` (*Outcome provenance*).

### D7. Public egress claim

The public claim changes from "one opt-in network client (the gateway)" to
**two opt-in network clients: the LLM gateway and the metadata sync client.
Both are off by default, and nothing is sent unless the operator enrols and
approves.** Loopback extension webhooks and the local dashboard listener are
unchanged in kind (loopback only). This must be stated prominently wherever
the egress posture is described; the implementing lanes must update `README.md` ("no telemetry, update check,
or upload" at ~597-614 and ~745; "No cross-machine sync or telemetry"),
`docs/adr/0026-local-monthly-shared-budget.md` (~911: local-only export, no
upload) and `doctor`'s telemetry finding (not made here; code and CLI output
are out of scope).

### D8. GJ3 metric definitions v1

Labelled **v1**; exact wording is to be confirmed by the founder before
release. Each metric is a ratio whose numerator **and denominator are always
shown**, with the count of tasks excluded for missing coverage.

- `on_budget`: settled amount <= the task's admission P90.
- `on_time`: duration <= the P90 duration.
- Overrun classification (a task whose settled amount exceeds admission P90):
  - `rational`: overrun on a successful outcome with no unauthorized
    boundary crossing;
  - `avoidable`: overrun on failure or abandonment, or with loop detection,
    or with post-hoc regret (ADR-0012);
  - `unclassified`: everything else, including every case where the outcome
    is not attested.
  - `not_evaluable`: the settled amount or the admission P90 is unknown, so
    "overrun" itself cannot be decided. It is reported separately and is
    never folded into `none`, an overrun class or either side of a ratio.
- Outcome-dependent classes will be sparse: outcome authority needs a
  separate principal (ADR-0017), so most installs report `unclassified` for
  most overruns. That is the correct, honest result, not a defect.

The golden fixtures in `schemas/sync/0.1/fixtures/` pin these definitions.

#### D8a. Loop, regret and overrun are distinct signals (founder decision D5, 2026-12-17)

Loop detection, post-hoc regret and an actual overrun are independently
observable. An overrun is established only by evidence that the applicable
budget (the task's admission P90 amount, same unit) was exceeded; a loop or
regret signal alone never makes a task an overrun. Signals coexist: a loop, a
regret and a failed outcome on one overrun are one overrun, classed
`avoidable`. Unknown stays unknown: an unknown amount, P90 or unit mismatch is
`not_evaluable` whatever loop or regret say, and an unknown regret or boundary
crossing is not "no regret" or "no crossing". Lateness (`on_time`) is a
separate fact and is not a cost overrun.

Compatibility with gj3-v1 and schema 0.2: no definition or schema change is
needed. The rule above is what `task_facts`, `schemas/sync/0.2/validate.py` and
the control plane's `gj3_facts` already implement (loop and regret are read only
inside the over-budget branch); `crates/domain/tests/gj3_signals.rs` now pins it.
The one gap is representational: `gj3.loop_detected` is a non-nullable boolean
in schema 0.2, so `false` means "not detected or not reported" and cannot
express "unknown". Governor 0.0.6 never sets it (the closed signal it records is
the `possible_tool_loop` replan trigger), so consumers must read `false` as
"none reported", never as a measured "no loop". Making it tri-state is a schema
0.3 candidate, not part of 0.0.6.

### D9. Sync client response handling

The control plane's ingest contract (record_id is a UUID v5 dedup key;
per-record `accepted | duplicate | rejected | conflict` inside a `200` batch
response; batch-level `409`, `422`, `401`, `403`) maps to client actions as
below. `batch_id` is unique per exactly `(tenant, installation, batch_id)` on the
control plane; a `409` means the stored digest for that triple differs from
the digest of the records just sent (the replay digest covers only the
`records` array). The
whole path runs in the daemon's `sync_tick`, off the admission path:
**no response, error or outage ever blocks, delays or changes admission.**

| Control-plane response | Outbox action | `sync status` shows |
|---|---|---|
| `200`, record `accepted` | ack: delete the row | `last_ack_at` advances; `outbox_pending` falls |
| `200`, record `duplicate` | ack: delete the row (already stored; redelivery is idempotent) | counted as `duplicate_acked` |
| `200`, record `rejected` | dead-letter: row moved to the dead-letter set with the server's reason code only; counted, added to the next `sync_gap` delta; never retried. Reasons `installation_mismatch`, `unknown_record_version`, `record_id` mismatch and `gj3_mismatch` are handled the same way | `dead_lettered` by reason, `last_rejection` |
| `200`, record `conflict` (same `record_id`, different digest already stored) | dead-letter the row with reason `record_conflict`; never retried unchanged, never silently dropped; an operator-visible integrity warning | `record_conflict` counter, `dead_lettered` reason `record_conflict` |
| `409` (stored digest for this `(tenant, installation, batch_id)` differs from the sent records) | keep rows; after the **first** `409` re-batch the same records under a **fresh** `batch_id` (safe: `record_id` dedup makes the redelivery idempotent). The outbox persists `batch_id` and the records digest so a retry of the same `batch_id` is byte-identical for `records`. Count `batch_conflict`; after 3 consecutive `409`s, pause | `batch_conflict` count; on pause, reason `batch_conflict` |
| `422` unknown `schema_version` or `field_set_digest` | keep rows, **pause**; never resend under a digest the server rejected | `paused`, reason `schema_version_unsupported` or `field_set_digest_rejected`, shown to the operator |
| `422` any other batch-level reason: inconsistent `sync_gap`; envelope `synthetic: true` in a real tenant; `records` count outside 1..100; oversize body (the control plane answers a batch-level `422`, never `413`) | keep rows, **pause** (a client bug; never resend unchanged) | `paused`, reason `unexpected_response`, with the server's reason code as detail in `sync status` |
| `401` | keep rows, **pause** | `paused`, reason `credential_rejected` (re-run `sync enroll` with a new credential) |
| `403` (batch-envelope `installation_id` differs from the credential's installation) | keep rows, **pause** | `paused`, reason `installation_mismatch` (credential/installation error) |
| `429`, `5xx`, timeout | keep rows; capped exponential backoff with jitter (honour `Retry-After`; ceiling 15 minutes) | `next_retry_at`, `consecutive_failures` |
| network down, DNS or TLS failure | keep rows; same backoff | same, reason `network_unreachable` |
| destination refused by the resolved-address deny-list, or any `3xx` | keep rows, **pause** | `paused`, reason `destination_refused` or `redirect_refused` |
| any other `4xx` | keep rows, **pause** (a client bug; do not guess) | `paused`, reason `unexpected_response` |

`sync_gap` and `sent_at` may differ between retries of the SAME `batch_id`
because the replay digest covers `records` only; a `409` is never caused by
those, so it is answered with a fresh `batch_id`, not a resend. Synthetic handling: a
real tenant rejects synthetic records per record and answers `422` to an
envelope `synthetic: true`; a synthetic (test-mode) tenant rejects
non-synthetic records. A Governor in test mode therefore sends
`synthetic: true` on both the batch and each of its records. A per-record
`rejected` is dead-lettered and counted, whatever the reason:
`installation_mismatch`, `unknown_record_version`, a `record_id` that does not
match its UUID v5 name, or `gj3_mismatch` (the receiver recomputes the gj3
facts from the record and rejects a mismatch; non-retryable). Only the
batch-envelope `403` pauses.

The client never sends an empty batch and never more than 100 records: the
minimum is 1 and an outbox larger than 100 rows is split across batches.

While paused no new row is written; each task closed meanwhile is counted in
`sync_gap` (see D6). The outbox row cap still applies to kept rows. Dead-letter
rows hold the record's metadata only and are deleted by `sync disable`.

### D10. Amendment (HORO-2936): schema 0.2 adds `replan` and `admission`; `guarantee` is populated

Founder-approved in Jira HORO-2820 (comments 31890 and 31892), tracked in
HORO-2936. The contract is slice G1; Rust emission is slice G2 (built, below).

- **Contents.** [`schemas/sync/0.2/`](../../schemas/sync/0.2/README.md) is 0.1
  plus two blocks. `replan`: `count` (automatic replans, integer or `null`),
  `by_trigger` (`possible_tool_loop`, `tool_call_count_exceeded`, `manual`, or
  `null`), `final_state` (`stable`, `replanned`,
  `escalated_awaiting_approval`, `unknown`). `admission`: `verdict` (`admit`,
  `approval_required`, `deny`, `not_evaluated`, `unknown`), `approval_kinds`
  and `deny_kinds` (closed variant names, unique, sorted). The constants are
  `libra.sync.task-record/0.2` and `libra.sync.batch/0.2`; 0.1 is untouched.
- **What the fields do not say.** `admission` is the verdict of the task's
  initial plan only. `approval_required` means approval was required, never
  that it was granted (the decision is not in the record and must not be
  inferred); `deny` means the task ran despite a cooperative deny, never that
  it was blocked. `replan.count` counts automatic replans and is not a
  timeline. Missing data is `null`/`unknown`, never 0.
- **Why closed enums only.** The new blocks hold integers and closed enums:
  no strings, ids or amounts. Local `replan_events.detail`,
  `ReplanReason.detail`, `DenyReason::ExternalPolicyRejected{provider_id,
  reason}` text and every projected or ceiling amount stay on the machine, so
  the change adds no new free-text path and the privacy statement of D6 and D7
  needs no widening. `sync preview --json` shows exactly these values.
- **Emission (G2, built).** The Governor embeds `schemas/sync/0.2` and emits
  `libra.sync.task-record/0.2` records in `libra.sync.batch/0.2` envelopes; the
  build's `field_set_digest` is `c2a27d8e3086a006e7f4c91cc61ff13ced20750a0ceeb350e81a024280af314d`
  (0.1 was `c2a9d393...`), and a test pins it to the digest the contract files
  record. The facts come from the local ledger when the receipt is written, in
  the same transaction as before:
  - `replan.count` is `replan_state.auto_replan_count` (a task that never
    replanned has no row: a known 0, which holds on the hooks path; a task that
    closes with no replan evaluation at all, for example a gateway-only task,
    also reads as that 0 and `stable`); `replan.by_trigger` counts that task's
    `replan_events` by their closed `trigger`; `replan.final_state` follows the
    daemon's own mapping (count at or over `max_auto_replans` is
    `escalated_awaiting_approval`, any count above 0 is `replanned`, else
    `stable`). `escalated_awaiting_approval` is inferred from the budget, not from
    a recorded escalation event, and `max_auto_replans` is the configuration at
    receipt time; `max_auto_replans = 0` reports every task as escalated, as the
    daemon's own status display does. `gj3.loop_detected` is unchanged and can
    be `false` while `replan.by_trigger.possible_tool_loop` is above 0. The
    budget is passed by the daemon at receipt
    (`SyncReceiptContext`). If the budget was not passed, a trigger text is
    outside the closed set, the ledger cannot be read, or the automatic events
    do not add up to the counter, the whole block is unknown: `count` and
    `by_trigger` null, `final_state` `unknown`; never 0.
  - `admission` is read from `plans.admission_json` of the task's initial plan
    (the earliest plan that replaces none), mapped to variant names only. No
    stored verdict is `not_evaluated`; no such plan or an unreadable verdict is
    `unknown`; an approval or deny verdict listing no kind is `unknown`. The
    stored verdict is whatever admission persisted on that plan after any external
    approval policy decision (an externally approved plan is stored, and sent,
    as `admit`; an external rejection is `deny` with `external_policy_rejected`);
    whether a
    human later granted an approval is not recorded and not inferred. `approval_kinds` and `deny_kinds` are unique and sorted.
  - A change in either block is a new revision of the task, like any other fact.
- **Digest change and re-approval (built).** Any schema change alters the
  `field_set_digest` (D6); 0.2's differs from 0.1's. This reuses the D6
  `paused_schema_change` state that the enqueue and `sync resume` paths already
  entered. G2 adds the missing idle edge: the daemon tick calls
  `sync_pause_if_schema_changed` on every pass that finds sync active and due
  (the first one interval after the daemon starts; a task closed sooner pauses
  it through the enqueue path),
  so an installation approved under 0.1 and `active` goes to
  `paused_schema_change` before anything is leased (`paused_by_operator` and
  `paused_delivery` installations send nothing; they are re-approved through
  `sync approve`, or convert on the next tick after `sync resume`);
  nothing is sent until the operator runs `sync approve --expect <new digest>`
  (which is also accepted before the first tick, from an `active` or paused
  state whose approved digest is not this build's; an explicit approval from
  `paused_by_operator` ends `active`, because the operator re-consents with the
  new digest). Rows queued under the 0.1
  digest stay queued and unsent until then (they show in `outbox_pending`) and
  are dead-lettered as `schema_changed` and counted in `sync_gap` at that
  approval. There is no automatic backfill and no
  silent consent migration: 0.2 applies only to tasks closed after the operator
  approves the new digest, and local governance (admission, budgets,
  replanning) is fully operational whatever the sync state: the check writes
  only the sync state row. `sync preview --json` lists only records of the
  build's schema and reports the rest as `stale_records_not_sent`.
- **Rollout order.** The control plane first accepts both 0.1 and 0.2 (a set of
  accepted digests, routed by `schema_version`; merged in the control plane). A Governor emits 0.2
  only after a control plane that accepts it is deployed (a release
  requirement, not something this repository can check); the reverse order
  makes every batch fail the digest check and pauses sync with
  `field_set_digest_rejected`. Slice order: G1 (contract), control-plane dual
  acceptance, G2 (this emission, released only after that deployment).
- **G0 (built; no schema change).** `guarantee` is populated at receipt from the
  label the shared-budget status document would emit for the mode that was
  running, passed through and never upgraded (D5). Anything not positively
  established is `unknown`:
  - hooks enforcement, Claude task: `admission_bounded_cooperative` only while
    the ledger holds an `active` or `settled` hooks admission hold for the main
    executor of this lane (no `agent_id`: this includes the `agent_absent`,
    `unattributed` and pre-attribution NULL kinds, because each is a hook that
    admitted the lane without naming a subagent), in any period; a task with no
    such hold is `unknown`. A subagent-only hold does not count, and neither does a
    `released` or `expired` hold. The evidence is lane-level: it shows the lane
    was admitted, not that the final turn was. A subagent session finalizing
    under a lane with no such hold reads `unknown` (fails closed);
  - gateway enforcement, Claude task: `gateway_reserved_modelled_worst_case`
    only while a `governor_held` gateway runs **and** this session has a
    gateway row in some pool, any budget period (it was routed through the
    gateway; a period rollover between routing and finalize does not erase
    that, a pinned test covers it); a
    session that bypassed the gateway, or a gateway that is configured but not
    held (`GatewayUnavailable`), gives `unknown`;
  - a shared-budget file that changed since the daemon started gives `unknown`
    (the mode in force at admit is not recorded per task, so a hooks/gateway
    flip cannot be told apart from steady state; this also downgrades an
    ordinary edit of the file, which is accepted);
  - a non-Claude (Codex) task gives `unknown`: no evidence that its lane was
    cooperatively admitted for this task is read, so the cooperative label is
    not assumed (conservative; a later slice may add that evidence);
  - no shared-budget file gives `none`; an invalid file, unavailable status or
    an unrecognised label gives `unknown`. No hard-cap label is produced in
    hooks mode.
  For this label only, `claude-code` and `claude_code` (the execution-identity
  spelling) are both the Claude provider; settlement, heartbeat and lane
  handling are unchanged and still match `claude-code` alone. The enum is unchanged, so the digest is unchanged. The
  enterprise slug `admission_bounded_cooperative_authority_reserved` is mapped
  in the protocol helper but never emitted by the daemon in this slice
  (a comment on `running_sync_guarantee` says so):
  enterprise-registered tasks in hooks mode get plain cooperative.
- **Month-end projections** (a forward projection of spend) remain future
  roadmap, not removed: they need a cap, open tasks and pool state, which no
  record carries.

### D11. Operator-supplied trust anchors for a private CA (HORO-2936)

An ordinary implementation decision inside the approved boundaries: no new data
leaves the machine and the privacy contract is unchanged. It is a
network-security surface, so it is deliberately narrow.

- **Why.** The client built its TLS configuration from the webpki roots only,
  so a self-hosted control plane behind a private CA could not be reached, and
  a real end-to-end run against a locally hosted control plane with a throwaway
  CA was impossible.
- **What.** `sync enroll --ca-file <pem>` (optional). The PEM is read once at
  enrolment: a regular file (no symlink), at most 64 KiB, one to 16
  `CERTIFICATE` blocks and nothing else. Any other PEM label, above all a
  private key, is refused, so a mistaken argument can never copy a key into the
  state directory; zero certificates, malformed PEM and a certificate that
  cannot serve as a trust anchor are refused too. It is validated before any
  ledger state is touched, then stored as `<state dir>/sync/ca.pem` with the
  credential's guarantees (`0700` directory, `0600` file, `O_NOFOLLOW`
  temporary file, atomic rename). If the credential or the CA cannot be
  written, the enrolment is rolled back as before. Enrolling without
  `--ca-file` removes any stale `ca.pem`.
- **Trust.** The client trusts the webpki roots **plus** these certificates
  (`ClientConfig.extra_roots`). They never replace the defaults, certificate
  name verification stays on, and because the client talks only to the enrolled
  endpoint they apply to that one destination. The destination deny-list is
  untouched: trust anchors do not relax address policy (a private address still
  needs `--allow-private-network`; loopback stays refused outside the test-only
  flag).
- **Delivery.** The daemon tick reads `ca.pem` with the credential file's checks
  (regular file, no symlink, owned by the effective user, mode `0600` or
  stricter, bounded) and requires it to still parse as certificates only. A
  present but insecure or unusable file defers delivery (`ca_insecure_mode`,
  `ca_unusable`, with backoff); it never falls back to the default roots and
  nothing is sent. A `ca.pem` without an enrolment is ignored. An absent file
  is indistinguishable from "no CA was enrolled" (the ledger stores no flag),
  so delivery proceeds on the default roots, which can only trust less: a
  private-CA endpoint then fails its handshake and retries, nothing unverified
  is trusted. Recording an expected-CA flag in `sync_state` would close that
  diagnostic gap and needs a migration; it is not done here.
- **Visibility.** `sync status`, `sync preview --json` and the dashboard sync
  document show `ca_pinned` and the SHA-256 fingerprint (hex) of each
  certificate, never the PEM.
- **Rotation and removal.** Rotation is `sync disable --yes` and a new
  `sync enroll --ca-file`; `disable` removes `ca.pem` with the credential under
  the same failure rule (state is left unchanged if either file cannot be
  removed).
- **What this does and does not protect.** It lets an operator reach a server
  they run, with name verification, without weakening the default roots. It is
  not pinning: any certificate that chains to a supplied anchor for the
  endpoint's name is accepted, so whoever holds that CA's key can impersonate
  the control plane and receive the bearer credential and the metadata. The
  operator is choosing that party. No revocation checking is added (rustls'
  default verifier does none). An attacker who can write the state directory
  can already read the credential, so `ca.pem` adds no weaker file.
- **IP-literal endpoints (read, not run).** The client accepts an https
  endpoint whose host is an IP literal. In the pinned versions
  (`hyper-rustls` 0.27.10, `rustls-webpki` 0.103.16, `rustls` 0.23.46,
  `rustls-pki-types` 1.15.1), `hyper-rustls`' default server-name resolver
  strips IPv6 brackets and builds a `ServerName` from the host, which is an
  IP-address name for a literal, and `rustls-webpki`
  `verify_is_valid_for_subject_name` matches an IP-address name only against
  `iPAddress` Subject Alternative Names (never the subject CN). So a literal-IP
  endpoint should verify against a certificate carrying that IP as an IP SAN,
  and should fail against a DNS-only certificate. **Not verified:** that by
  running a TLS handshake (no TLS server is part of the unit tests; the real
  handshake belongs to the end-to-end run), and whether `webpki` accepts a
  non-CA end-entity certificate supplied as the anchor (supply the CA, not the
  server certificate). Because loopback is refused, a same-machine real run
  needs a LAN address or a DNS name resolving to a private address, both with
  `--allow-private-network --confirm-private-network`, and a certificate whose
  SAN matches the name or IP used in `--endpoint`.
- **Dependencies.** `sync-client` now names `rustls` (to build the one TLS
  configuration; it is already linked through `hyper-rustls`), `webpki-roots`
  (already linked) and `sha2` (fingerprints). The static egress guard gets a
  per-dependency row for `rustls`; the others are not network crates. PEM
  parsing uses `rustls-pki-types`, reached through `rustls::pki_types`.

## Consequences

- A user can see local budget and task metadata without any network egress;
  the dashboard cannot be reached from another machine, another browser
  origin, or by DNS rebinding.
- Two opt-in network clients exist, each with a destination rule, an
  approval step and a pinning test. The first-order egress statement in
  `docs/egress-inventory.md` stays true only after the implementing lanes
  update it; until then the planned rows are marked **planned, not
  implemented**.
- A new outbox table and a migration are required (delivered in migration 0026).
  The earlier plan for a daemon protocol surface (`SyncLease`/`SyncAck`) with a
  `PROTOCOL_VERSION` bump was dropped: the sync client is called in process
  (see D6 *Delivery*).
- Team-level aggregates can only be as complete as enrolment and outcome
  coverage; the schema carries coverage flags so absence is visible.

## Not decided here / open

- Final wording of the GJ3 metrics (founder confirmation before release).
- The receiving endpoint's own contract (server side is out of scope).
- Whether `provider_billed` is ever produced (needs its own ADR).
- ADR numbering: `0019` exists twice in `docs/adr/`; this ADR takes `0028`,
  the next free number, and does not renumber anything.
