# ADR-0028: Local dashboard listener and opt-in metadata sync client (HORO-2821)

## Status

Proposed (contract only). Nothing in this ADR is implemented: it adds no
code, no crate, no CLI output and no release version. Later lanes of epic
HORO-2820 (Libra v0.0.6 hybrid governance dashboard) implement it against the
contracts committed beside it:

- [`docs/api/libra-local-dashboard-v1.yaml`](../api/libra-local-dashboard-v1.yaml)
- [`schemas/sync/0.1/`](../../schemas/sync/0.1/README.md)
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
  labelled hard caps**; only the opt-in gateway in `governor_held` mode may
  claim a per-request hard cap, and only as ADR-0026 states.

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
| Other local users / browser tabs | 256-bit per-run random token; printed once as a URL with the token in the **fragment** (`#t=...`, never sent to the server or logged); the page moves it to `sessionStorage`; every API call sends `Authorization: Bearer`; constant-time comparison; no token in query strings or cookies |
| DNS rebinding | `Host` header allowlist (`127.0.0.1:<port>`, `[::1]:<port>`, and `localhost:<port>` only if the listener also bound loopback); anything else is `421` |
| Cross-site requests | `GET` and `HEAD` only; every other method `405`; no CORS headers; a foreign `Origin` is rejected `403` |
| Content injection | `Content-Security-Policy: default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'`; `X-Content-Type-Options: nosniff`; `Referrer-Policy: no-referrer`; API responses `Cache-Control: no-store` |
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
`governor_held` label. Freshness (ADR-0022 `LedgerFreshness`) and the
status `state` (`not_configured`, `daemon_unreachable`, `reported`) are
shown as-is, with explicit empty/stale/unavailable states in the API.

### D6. Metadata sync client (off by default)

- A new in-tree crate `crates/sync-client`, off by default, reusing the
  gateway's reviewed `hyper-rustls`/`webpki-roots` stack (no new TLS or HTTP
  client family).
- **Outbox.** While (and only while) enrolled, the ledger writes a sync
  outbox row **in the same transaction** that closes or settles a task. Not
  enrolled means no row is written. The record is a closed Rust type
  `SyncTaskRecordV1` validated against
  `schemas/sync/0.1/task-record.schema.json` (`additionalProperties: false`
  at every level); a field not in the type cannot be serialized.
- **Delivery.** Network I/O is performed by a new `crates/daemon/src/sync_tick.rs`,
  off the socket accept loop, which exchanges `SyncLease`/`SyncAck` messages
  with the sync client over the daemon's existing Unix socket protocol
  (`PROTOCOL_VERSION` bump required in the implementing lane, as with
  ADR-0022). Retries use capped exponential backoff, ceiling 15 minutes.
  Sync failure never blocks, delays or changes admission.
- **Backpressure.** The outbox has a row cap. On overflow the oldest rows are
  dropped and a counted `sync_gap` is recorded; the dashboard shows it as
  unknown coverage, never as zero.
- **Enrolment.** `sync enroll --endpoint <https-url> --installation-id <uuid> --credential-stdin [--ca-file <path>]`.
  The credential is read from stdin only (never an argument) and stored in a
  `0600` file. The operator approves the exact field-set digest with
  `sync approve --expect <digest>` (same shape as `corporate-budget approve`).
  Any schema change alters the digest and **pauses sync** until re-approved.
- **Transport rules.** HTTPS only (loopback plaintext only behind an explicit
  test-only flag); the endpoint host is pinned at enrolment; redirects are
  never followed; no proxy-supplied destination.
- **Operator surface.** `sync status`, `sync preview --json` (prints exactly
  the batch that would be sent, from the same serializer), `sync pause`,
  `sync disable` (disable also clears the outbox).

### D7. Public egress claim

The public claim changes from "one opt-in network client (the gateway)" to
**two opt-in network clients: the LLM gateway and the metadata sync client.
Both are off by default, and nothing is sent unless the operator enrols and
approves.** Loopback extension webhooks and the local dashboard listener are
unchanged in kind (loopback only). This must be stated prominently wherever
the egress posture is described; the README's "no cross-machine sync"
statements and `doctor`'s telemetry finding need matching updates in the
implementing lanes (not made here; code and CLI output are out of scope).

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
- Outcome-dependent classes will be sparse: outcome authority needs a
  separate principal (ADR-0017), so most installs report `unclassified` for
  most overruns. That is the correct, honest result, not a defect.

The golden fixtures in `schemas/sync/0.1/fixtures/` pin these definitions.

## Consequences

- A user can see local budget and task metadata without any network egress;
  the dashboard cannot be reached from another machine, another browser
  origin, or by DNS rebinding.
- Two opt-in network clients exist, each with a destination rule, an
  approval step and a pinning test. The first-order egress statement in
  `docs/egress-inventory.md` stays true only after the implementing lanes
  update it; until then the planned rows are marked **planned, not
  implemented**.
- A new daemon protocol surface (`SyncLease`/`SyncAck`) and a new outbox
  table are required, with a `PROTOCOL_VERSION` bump and a migration in the
  implementing lanes.
- Team-level aggregates can only be as complete as enrolment and outcome
  coverage; the schema carries coverage flags so absence is visible.

## Not decided here / open

- Final wording of the GJ3 metrics (founder confirmation before release).
- The receiving endpoint's own contract (server side is out of scope).
- Whether `provider_billed` is ever produced (needs its own ADR).
- ADR numbering: `0019` exists twice in `docs/adr/`; this ADR takes `0028`,
  the next free number, and does not renumber anything.
