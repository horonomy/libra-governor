# Corporate budget authority contract: `libra.corporate-budget/0.1`

Status: design contract for v0.0.5 (HORO-2570, [ADR-0027](../adr/0027-enterprise-budget-authority.md)).
Nothing here is implemented by the document slice; later slices build the
crate, daemon and CLI against it. Machine-readable schemas live in
[`schemas/corporate-budget/0.1/`](../../schemas/corporate-budget/0.1/).

An **authority** is the enterprise budget service that owns one pool's
balance. A **connector** is the approved executable that Libra spawns to talk
to that authority. This contract is the stdio interface between Libra and the
connector, plus the semantics the authority behind it must honour. Every
guarantee below is stated **given a conforming authority** (section 7).

This capability is **separate from quota observation**
([`docs/quota-observation/`](../quota-observation/author-guide.md)). It never
feeds the HORO-1915 `ProviderSnapshot` arithmetic, and a quota-observation
registration is rejected by this loader (and the reverse).

## 1. Transport and framing

The transport is the quota-observation one-shot stdio runner
(`crates/quota-observation/src/runner.rs`, described for extension authors in
`docs/quota-observation/author-guide.md`, "Runtime contract"). This contract
adds no new framing. The corporate crate uses the shared `oneshot-runner`
crate (extracted from quota observation by slice P2); it never references
`quota_observation` and duplicates none of the spawn lock or process-group
logic. Slice P4 must add parity tests showing identical framing, caps and
timeout behaviour. Per invocation:

- Libra spawns the exact approved absolute executable with the fixed argv from
  the registration. The environment is cleared and set to exactly
  `LANG=C.UTF-8` and `LC_ALL=C.UTF-8`. Working directory is `/`. stderr is
  discarded. Libra passes **no credential**; the connector reads its own from
  its own store.
- **One request frame in**: exactly one JSON document written to stdin, then
  stdin is closed. Request cap: **16 KiB** (`MAX_REQUEST_BYTES`).
- **One response frame out**: exactly one JSON document on stdout, optionally
  followed by one trailing `\n`, nothing else (`parse_single_frame`). Response
  cap: **64 KiB** (`MAX_RESPONSE_BYTES`); an over-cap response is killed
  immediately.
- **Exit code must be 0.** A non-zero or signalled exit is a connector failure
  regardless of what was written. An authority-level refusal is an error frame
  (section 5) with exit code 0.
- One deadline bounds start, write, read and exit together. On timeout the
  owned process group is killed. Worst case before return is
  `timeout_ms + 2 s` (`JOIN_GRACE` twice).
- `timeout_ms` is `100..=1500` for this capability (narrower than quota
  observation's `100..=10000`). With the 2 s grace, one request on an **idle**
  serial daemon stays under the 5 s client timeout. The daemon accepts
  serially, so requests queued behind a slow connector call add to that and can
  exceed 5 s; the hook then fails closed (safe direction, poor UX).

Every invocation is one op. The connector keeps no state between invocations
that Libra relies on; durable state lives in the authority.

## 2. Registration

Operator-authored JSON, approved by digest. Schema:
[`registration.schema.json`](../../schemas/corporate-budget/0.1/registration.schema.json).

| Field | Rule |
|---|---|
| `capability` | Fixed `corporate_budget_authority` |
| `contract_version` | Fixed `libra.corporate-budget/0.1` |
| `registration_id`, `connector_id`, `connector_version` | Non-empty identifiers |
| `enabled` | boolean |
| `transport` | `kind: oneshot_stdio`, absolute `executable`, fixed `args`, `environment` only `LANG`/`LC_ALL`, each exactly `C.UTF-8`. No PATH or workspace discovery |
| `timeout_ms` | `100..=1500` |
| `binding.authority_id` | Stable id of the budget service |
| `binding.pool` | `account_fingerprint` and `pool_alias` (PoolId = fingerprint/alias only) |
| `binding.unit` | `usd_cents` (only unit in v0.0.5) |
| `binding.amount_basis` | Settle basis label, for example `libra-list-price-equivalent-usd` |
| `binding.max_staleness_secs` | `1..=3600` |
| `binding.lease_secs` | `3600..=2678400` (at least the local hold TTL, at most 31 days) |
| `trust_mode` | Fixed `budget_authority` |
| `approval` | Executable, manifest and launch-tuple sha256, runtime-file digests, `endpoint_owner`, consent. `approved: true` requires all three digests to be non-empty 64-hex. All are re-measured before **every** invocation; drift fails closed until reapproval |

The manifest digest covers the registration without its `approval` block, so
changing the binding forces reapproval. The registration directory is
`<state_dir>/corporate-budget/registrations/`, separate from quota
observation's.

`describe` is called at approval time (and by operator `verify`), and its
capability result is cached with the approval. It is **not** an Admit-time
call.

## 3. Request

Schema: [`request.schema.json`](../../schemas/corporate-budget/0.1/request.schema.json).
Every request carries:

| Field | Meaning |
|---|---|
| `contract_version` | `libra.corporate-budget/0.1` |
| `op` | One of `describe`, `balance`, `reserve`, `settle`, `release`, `charge`, `get` |
| `installation_id` | Random UUID created once per Libra state dir at first registration and bound locally to that directory (see section 8); a copy of the directory is refused, never sent |
| `pool` | `{account_fingerprint, pool_alias}` from the approved binding |
| `unit` | `usd_cents` |

Amounts are canonical decimal strings: `0` or `[1-9][0-9]*`, no sign, no
leading zero, no exponent, no float (a reserve `amount` is at least 1).
`balance.remaining` alone may be negative. Libra computes the balance identity
and every sum in i128 and enforces the `i64::MAX` bound on every amount itself
(the schema pattern bounds only the digit count); it never clamps or rounds.

### Idempotency

The authority's idempotency key is **`(installation_id, op_class, request_id)`**.

- `reserve` ids are Libra-generated `<installation_id>:<uuid>`.
- `settle`, `release` and `get` reuse the **reserve's** `request_id` under their
  own `op_class`.
- `charge` ids are a **random UUID**, never derived from a ledger row id (row
  ids can be reused after a restore or prune).

A retry of the same intent reuses the same id; a new intent gets a new one.
A replay with identical content returns the original result; a replay with
different content is error `conflict`.

### Ops

| Op | Extra request fields | Success `result` | Semantics |
|---|---|---|---|
| `describe` | none | `capabilities{reserve,settle,release,charge,get}`, `accepted_bases[]`, `max_hold` | If any capability is false the registration cannot be the admission source. A gauge-only service belongs in quota observation. The envelope has no `balance` |
| `balance` | none | `{}` | Read only. Refresh; never a grant |
| `reserve` | `request_id`, `amount`, `lease_secs`, `lane_ref` | `{decision:"granted", hold_ref, amount, lease_expires_at}` or `{decision:"denied", code}`, `code` in `insufficient`, `not_authorized`, `pool_closed`, `amount_too_large`, `request_fenced` | Atomic: grant only if `remaining >= amount`. Replay returns the original decision. A fenced id is denied `request_fenced` (section 7). `hold_ref` is informational only; Libra keys nothing on it. `lane_ref` is an HMAC-SHA256 of the lane under an installation-local random key (0600), never a raw or bare-hashed session id |
| `settle` | `request_id` (reserve's), `seq` (integer >= 1), `actual`, `usage_known`, `basis`, `pricing_version` | `{state:"settled"\|"already_final", final, version}` | A settle with a higher `seq` **amends** an earlier settle of the same hold; same `seq` with the same `actual`, `usage_known`, `basis` and `pricing_version` is a replayed no-op; same `seq` with any of those different is `conflict`; a lower `seq` than already applied is `already_final`. `basis = "local_expiry"` is reserved: every authority MUST accept it, and it is exempt from `accepted_bases`. `actual > amount` is accepted as an overrun, never clamped. Accepted after lease lapse (replaces the provisional lapse charge). On a hold already released, `already_final`, no change |
| `release` | `request_id` (reserve's) | `{state:"released"\|"already_final"\|"unknown_request"}` | Idempotent. `unknown_request` counts as success and **fences** the id (section 7). On a settled hold: `already_final`, no change. On a lapsed hold (provisional charge, never settled) it refunds the provisional charge; Libra sends this only for a hold it proved never started |
| `charge` | `request_id` (random UUID), `amount`, `usage_known`, `basis`, `event_window_hint?` | `{state:"charged", version, window_id}` | Post-hoc spend with no hold. **Never refused for lack of capacity**; may fail only for identity, binding or `conflict`. See window attribution below |
| `get` | `request_id` (reserve's) | `{state, amount?, final?}`, `state` in `unknown`, `granted`, `denied`, `settled`, `released`, `lapsed`; `amount` required for `granted`, `final` for `settled` | In-doubt recovery. Read only. `unknown` **fences** the id (section 7) |

`usage_known` says whether the amount came from measured usage or an estimate.

### Settle sequence numbers

Libra persists a per-hold `settle_seq` counter in the journal and allocates the
next integer (1, 2, 3, ...) for each settle of that hold. On **every** settle
result, including `already_final`, Libra compares `result.final` with its own
`actual` and, on a mismatch, raises the same operator alarm as `conflict` (a
settle-after-release answered `already_final` is not success).

### Window attribution of a charge

`event_window_hint` is the authority's own window id (`envelope.window.id`) as
last seen when the spend was observed, if known. The authority MUST attribute
the charge to that window if it is still open, else to its current window, and
report the window it used in `result.window_id`. Month-end late charges are
therefore attributed by hint, not by arrival time. A `settle` always goes to the
window of its hold.

## 4. Response and Libra's per-field checks

Schema: [`response.schema.json`](../../schemas/corporate-budget/0.1/response.schema.json).
A success frame is `{contract_version, ok: true, op, request_id?, envelope, result}`.
`request_id` is an **echo and is required in every response to an op that
carries one** (`reserve`, `settle`, `release`, `charge`, `get`); `describe` and
`balance` carry none. `envelope.balance` is required in every response except
`describe`. Libra verifies the envelope field by field before using any part of
the result:

| Field | Meaning | Libra rule |
|---|---|---|
| `contract_version` | `libra.corporate-budget/0.1` | Exact match, else `incompatible` |
| `op`, `request_id` | Echoes | Must equal the request, else `invalid` |
| `envelope.authority_id` | Stable id of the budget service | Must equal `binding.authority_id` |
| `envelope.pool` | `account_fingerprint`, `pool_alias` | Must equal the binding; mismatch is `wrong_pool` |
| `envelope.scope` | `{kind: org\|team\|project\|user, id, display}` | Display only; never inferred from a session id |
| `envelope.principal` | The authority's opaque view of this installation | Display and audit; never proves session membership |
| `envelope.unit` | `usd_cents` | Must match |
| `envelope.window` | `{id, kind: calendar_month\|fixed\|rolling\|opaque, start?, end?, time_zone?}` | Authority-owned; Libra never derives it |
| `envelope.balance` | `{limit, spent_settled, held_active, spent_other, remaining, version}` as decimal strings | `remaining == limit - spent_settled - spent_other - held_active` (i128), else `invalid`. `remaining` may be negative (`"-123"`) to report an overrun |
| `envelope.balance.version` | Monotonic per (pool, window) | The cached balance is keyed by `window.id`; a lower `version` is ignored for display **only within the same `window.id`**. It never gates a grant |
| `envelope.as_of` | Authority clock, RFC 3339 | Display only. Freshness uses the **local** receipt time. More than 5 minutes ahead of local time prints a skew warning and gates nothing |
| `reserve` `granted` result | `request_id` echo (top level), `amount` | `result.amount` must equal the requested amount. **Partial grants are not accepted**: a mismatch is `invalid` and enters in-doubt recovery. `lease_expires_at` is display only |

**Current window.** For Status, the statusline and the renewal freshness check,
the current window is the `window.id` of the most recent `reserve` or `balance`
response by local receipt time. `settle`, `charge` and `get` envelopes never
change the current window and never drive that check.

Authority-controlled display strings (`scope.display`, `scope.id`,
`principal`, window and connector text) are sanitized before Libra prints
them: control characters and ANSI escapes are stripped and the text is cut to
64 characters.

Three categories stay distinguishable and are never summed: provider
observations (quota observation, not in this path), corporate allocation and
authority-reported spend (`balance.*`, with `spent_other` covering non-Libra
sources), and Libra's own holds and settled usage on this installation (local
rows, shown as already included in the authority figures and never subtracted
from `remaining`).

## 5. Errors and retry

Any op may return `{contract_version, ok: false, error: {code, retry}}` with
exit code 0. `retry` is `never` or `later`. Libra stores and prints only the
code, never raw stderr or payload.

`conflict` on `settle` or `charge` is a **hard operator-visible alarm**: doctor
reports an Error, status shows it, the spend stays in the journal as
`rejected`, status counts it as `unsynced_conflict`, and it is never silently
dropped and never blindly retried.

### Admit outcome table (every code fails closed)

Every row denies the prompt; the turn never starts. "Recovery" means the op is
`in_doubt` and resolved only by `get` then `release` (section 9). **A reserve
whose outcome is unknown is never replayed after the turn was denied
locally.** The local hold is always released in the same request. When the
circuit is open, Admit denies **before journaling**: no `pending` op is ever
created for a request that was never sent.

| Outcome | Deny reason | Journal op | Circuit | Notes |
|---|---|---|---|---|
| Denial `insufficient` | `authority_denied` | `rejected` (final) | closed | Remaining shown |
| Denial `not_authorized` | `authority_denied` | `rejected` (final) | closed | `last_error` |
| Denial `pool_closed` | `authority_denied` | `rejected` (final) | closed | |
| Denial `amount_too_large` | `authority_denied` | `rejected` (final) | closed | Operator lowers the turn hold |
| Denial `request_fenced` | `authority_denied` | `rejected` (final) | closed | Doctor Error; next Admit uses a fresh id |
| Error `unavailable` (`later`) | `authority_unavailable` | `in_doubt` | opens | |
| Error `internal` (`later`) | `authority_unavailable` | `in_doubt` | opens | |
| Error `unauthenticated` | `authority_unavailable` | `in_doubt` | opens | Doctor Error until the operator fixes the connector credential. While it persists, recovery (`get`, `release`) stalls and an orphan grant stays a permanent provisional charge |
| Error `not_authorized` | `authority_denied` | `rejected` (final) | closed | |
| Error `wrong_pool` (`never`) | `authority_unavailable` | `in_doubt`, recovery only | opens | Doctor Error. Not retried |
| Error `conflict` | `authority_unavailable` | `in_doubt` | closed | Doctor Error alarm; recovery via `get` |
| Error `invalid` | `authority_unavailable` | `in_doubt` | opens | Doctor Error |
| Error `incompatible` | `config_invalid` | `in_doubt` | opens | Doctor Error |
| Timeout, non-zero exit, malformed, over-cap or trailing output, envelope check failure, echo mismatch, partial grant | `authority_unavailable` | `in_doubt` | opens | |

Outside Admit, retry of **settle, charge and release** is allowed because they
are idempotent and carry the original id: `later` and connector failures leave
the op pending with exponential backoff capped at 15 minutes and the same id;
`never` is surfaced and not retried. One circuit breaker is shared by admission
and the reconciler: after a failure no connector is spawned for 30 s, with
exponential backoff. An `Admit` makes at most one connector call (`reserve`, or
one `balance` for a new-turn renewal with a stale cache). A reconciler pass
after a request makes at most one call; larger drains (up to 8 ops) run only on
heartbeat, the explicit `Reconcile` request and daemon start.

The heartbeat is a daemon tick, not request traffic: every 60 s (plus up to
12.5% jitter) while an `enterprise` block is in force, it asks the accept loop
for one `Reconcile`, so a connector spawn is serialised with `Admit` and never
overlaps it. The accept loop is serial and a hook client gives up after 5 s, so
a tick pass is small: at most 2 calls, and no new call starts once 3 s have
elapsed (a call already running finishes; the first call is always allowed). A
pass that is paused (open circuit, unusable registration) or that only failed
doubles the wait, up to 15 minutes, and resets on the next pass that makes
headway; a tick that gets no answer because the daemon is busy keeps its
cadence for the first two in a row and backs off from the third. Each pass first sweeps expired local holds, then reports in-doubt
reserves, rejected ops and the owed backlog. The up-to-8-call budget is for
daemon start and the explicit `Reconcile` request, which carries no wall-clock
bound by default and so can hold the accept loop for as long as its calls take.
Without the block no tick pass runs; removing the block live switches
enterprise mode off at the next request or reconcile, not at the heartbeat.

## 6. Lease and lapse

Libra sends durations (`lease_secs`), never absolute deadlines, and tracks the
lease locally as `send_time + lease_secs` (conservative); the authority's
`lease_expires_at` is display only. The local lease and the freshness of a
cached balance are read on **both** the monotonic and the wall clock and the
larger age counts, because the monotonic clock stops while a laptop sleeps. A
daemon restart (nothing is persisted) counts the lease as **elapsed**
(fresh-reserve path). A wall clock that reads earlier than the moment the lease
was sent counts the lease as elapsed and a cached balance as stale; a smaller
backward step is not detected.

When `lease_secs` passes with no `settle` or `release`, the authority lapses
the hold into a **provisional charge at its full amount**. This is
conservative: the spend may have happened on a crashed installation. A hold
never lapses into a free release. A `settle` after lapse replaces the
provisional charge (by `seq`, see section 3); `release` refunds a lapsed hold
only when Libra has proved the turn never started.

**Effect on Libra's reuse of a hold.**

- A re-prompt that **starts a new turn** on an existing lane may reuse the
  lane's hold only if its reserve op is `acked` **and** the local lease has not
  elapsed. Otherwise it takes the fresh-reserve path with a **new
  `request_id`**; the lane's previous hold stays keyed to its old id and is
  settled or charged to that old id. A lapsed lease never authorizes a new turn.
- Mid-turn `PreToolUse` on a hold whose lease already lapsed is still
  `admitted`: the authority has already charged the full hold amount
  provisionally, so that spend is counted. Status and doctor mark the lane
  `lease_lapsed`.

## 7. Conformance obligations of an authority

A conforming authority (behind its connector) MUST:

1. Make `reserve` atomic across all callers of the pool: grant only if
   `remaining >= amount`.
2. Be idempotent on `(installation_id, op_class, request_id)` for `reserve`,
   `settle`, `release` and `charge`: original result on replay, `conflict` on
   different content.
3. Apply `settle` by `seq` (higher amends; same seq with the same `actual`,
   `usage_known`, `basis` and `pricing_version` is a no-op; same seq with any
   difference is `conflict`), accept the reserved basis `local_expiry`, record
   an overrun without clamping, and accept `settle` after lapse.
4. Implement the lapse rule of section 6.
5. Never refuse `charge` for capacity, and attribute it to its window as in
   section 3.
6. Define settle-after-release and release-after-settle as `already_final`
   with no change.
7. **Fence request ids.** After the authority answers `get` with `unknown` or
   `release` with `unknown_request`, that `request_id` is fenced: a later
   `reserve` with it is refused `denied` / `request_fenced` (or auto-released),
   so an in-flight or late reserve can never become an orphan grant. The
   fence is retained for at least `lease_secs + 3600 s`. A later `get` of a
   fenced id returns `unknown` again.
8. Make `get` and `release` safe for in-doubt recovery. `get` is read-only
   except that an `unknown` answer fences the id.
9. Return envelopes whose `authority_id`, `pool`, `unit` and balance identity
   match the binding, a monotonic `balance.version` per window, and
   `request_id` echoes.
10. Authenticate callers and bind them to a pool and principal itself.
11. Report `describe.capabilities` truthfully.

A conformance suite must include a test for each item, including: fence (a
late `reserve` after `get`-unknown or `release`-unknown_request is
`request_fenced`, and a later `get` is `unknown` again); settle `seq` amend,
replay and conflict (including a differing `usage_known`, `basis` or
`pricing_version`); the `local_expiry` basis; settle-after-release and
release-after-settle; and a hinted `charge` after month end.

## 8. Libra failure behaviour

| Condition | Admit | Check (PreToolUse) | Reconciler | Status |
|---|---|---|---|---|
| No `shared-budget.json` | unchanged `not_configured` | unchanged | none | unchanged |
| Local file, no `enterprise` block | unchanged local path (byte-identical) | unchanged | not running | unchanged, no `enterprise` field |
| Registration missing, disabled, unapproved, digest drift, describe incapable or binding mismatch | deny `config_invalid` (detail names the cause) | deny-equivalent `config_invalid` | paused | `enterprise.connector_state` |
| Authority outcomes | section 5 table | lane with a live `acked` hold: `admitted`; no `acked` hold: deny `authority_unavailable`-class, **never** a local-only admit, even with a healthy authority | retries with backoff | `freshness: unavailable` |
| Cached balance older than `max_staleness_secs` | not consulted (authority decides at reserve) | as above | refresh | `freshness: stale`, age shown |
| Daemon unreachable | existing rule: deny at prompt | existing hook rule: allow and log | none | existing |

Under the `enterprise` block **no new turn can start without prompt admission
through the daemon and the authority.** `PreToolUse` "daemon unreachable ->
allow and log" only continues a turn that was already admitted (the existing
hook rule); it is not a fallback to unlimited.

Libra never falls back to the local cap alone or to unlimited when the block is
present. **Deleting the block** is a same-user operator action. When the ledger
shows enterprise mode was enabled (the P5 `enterprise_charge_scan.enabled`
state) but the block is absent, doctor reports an Error; rows booked while the
block is absent are not mirrored (disclosed). **Cloning or restoring a state
dir** would make two hosts share an idempotency namespace, so the id is bound
locally to its directory (inode and birth time of `corporate-budget/`, never
sent). A copied, restored or cross-volume-moved directory is refused with
`config_invalid` / `installation_cloned`: it admits nothing and sends nothing
under the original id, and the start-up drain, the tick and `Reconcile` pause.
`rotate-installation-id --abandon-copied-ops` gives the copy a new id and lane
key and abandons its copied owed operations locally (`abandoned_clone`); they
belong to the original, which mirrors them. A same-user process can rewrite or
delete the binding, and block-level copies (disk image, VM clone, filesystem
send) keep inodes; this is disclosed, not defended against. A copy taken
before the original was first bound binds itself on its first start, and where
the filesystem records no birth time only the inode is compared. Abandoned
operations are never sent, so spend a copy booked on a live hold reaches the
authority only through the original (its `local_expiry` settle or its own
settle) and can be under-reported; a restored backup whose original is gone
loses its owed operations. The connector path
trust check (executable, runtime files and every directory on their path) runs
before every spawn and on Check and Admit (`connector_untrusted:<reason>`).

### Status surfaces

`shared-budget status --json` gains an `enterprise` object only under the
block (absent otherwise; every existing field is unchanged): `guarantee`
(`admission-bounded-cooperative-authority-reserved`), `registration_id`,
`connector_state` (`ready`; `unusable` with a cause code; or `busy` when an
admission or reconcile held the runtime and the status read did not wait),
`installation_id`,
`breaker_open`, `consecutive_failures`, `freshness` (`fresh`, `stale`,
`unavailable`: no balance cached since the daemon started, or, when `busy`, not
read on this call), `max_staleness_secs`, `balance` (the authority's figures, its
sanitized `window_id` and `as_of`, and `age_secs`), `unresolved_reserves`,
`mirror_backlog` with the oldest age of its journalled items and a count of
items not yet journalled (age unknown, never reported as young), `rejected_ops`
with `rejected_by_code` and `unsynced_conflict` (rejected `conflict` ops),
`in_doubt_by_code`, `lease_lapsed_holds` (live acked holds whose local lease has
elapsed; a daemon restart counts every lease as elapsed), `orphan_expiries`, and
`not_covered` (the section 10 limits). It is read from the ledger and daemon
memory and never calls the connector. `doctor` adds registration, identity-file
mode, connector-digest (measured from disk, connector not run), breaker,
balance-age, backlog, rejected-op and orphan-expiry checks; a check that could
not run is a warning that says so, never a pass.

## 9. Coordination rules

**Single owner.** The authority owns `limit`, `spent_*`, `held_active` and
`remaining`. Each installation is one client; none admits against a number it
computed.

**Admission sequence (a new hold only).**

1. Local gate context plus enterprise configuration, registration and approval
   verification.
2. Local reserve against the installation ceiling. Denial is `cap_exhausted`
   with detail `local_ceiling`; the authority is not contacted.
3. In one ledger transaction with the grant, insert a journal op
   `{op: reserve, request_id, reservation_id, amount, state: pending}`.
4. Spawn the connector `reserve`.
5. Outcome per the section 5 table. `granted` with the checks of section 4
   passing: mark `acked`, update the cached balance, allow.

**Renewal.** A hold may be reused only when its reserve op is `acked` and, for a
new turn, the local lease has not elapsed (section 6). A live local hold whose
op is `pending`, `in_doubt` or missing is never renewed, reused or reported
admitted; it is released locally and the Admit takes the fresh-reserve path with
a new id. A new-turn re-prompt additionally needs a fresh cached
`remaining + held >= turn_hold`, else one `balance` call; if that fails it
denies `authority_unavailable`.

**In-doubt recovery (never replay).** The reconciler calls `get(request_id)`:
`granted` then `release` (the turn was denied locally); `unknown`, `denied` or
`released` then resolved (and the authority fences the id); `lapsed` then
`release`, which refunds the provisional charge (valid because the hold never
started). A reserve is never re-sent. A crash between steps 4 and 5 leaves the
op `pending`; at daemon start every `pending` op becomes `in_doubt` and its
local hold is released before the socket accepts.

**Delayed settlement.** Stop, SubagentStop, SessionEnd settle locally as today.
The reconciler mirrors final local rows from the journal:

- a settled hold sends `settle(seq=1, actual)`;
- a charge row sends `charge` with a random UUID recorded in the journal and
  `event_window_hint` when known;
- a hold released after a grant sends `release`;
- a local hold that **expires unsettled** is classified by the reconciler:
  - **Superseded expiry**: the local ledger shows a later final record in the
    same lane after the hold's start (a later settled hold, `SettleTail` or
    charge row that re-measured those records, as ADR-0026 describes). Only
    then does Libra mirror
    `settle(seq=1, actual=0, usage_known=false, basis="local_expiry")`; the
    spend is carried by that later settle or charge, so nothing is counted
    twice and the provisional lapse charge is replaced.
  - **Orphan expiry**: no later final activity in the lane (crashed or
    abandoned turn, nothing re-measured). Libra sends **nothing**; the
    authority's provisional full-hold charge stays as the conservative record,
    counted once at the hold amount. If a later record re-measures it, the op
    becomes superseded on a later pass and the `settle(seq=1, 0)` plus later
    carrier applies; if a real settle arrives after expiry it is sent as the
    next `seq` and amends.

  Trade-off (disclosed): an orphan expiry stays over-counted at the hold amount
  until amended. That is the safe direction; it never becomes a free release.

Rows booked while the `enterprise` block was not in force are never mirrored.
Ops survive restarts; nothing is dropped.

**Double-spend rules.** Concurrent claims are serialised by the authority's
atomic reserve; Libra's installation ceiling is extra and never relaxes it.
Retries reuse the id (except a reserve, which is never replayed). Duplicate
settlement is idempotent by `seq`. Over-settlement is recorded as an overrun,
`remaining` may go negative, and later reserves are denied. Out-of-order
replies are handled by `balance.version` within a `window.id`.

## 10. What Libra can and cannot guarantee

Given a conforming authority, Libra can guarantee:

- No Libra-gated turn on any installation of the pool starts unless the
  authority granted a hold for it.
- Holds, settlements and charges reach the authority at least once and are
  applied exactly once (idempotent ids, durable journal).
- An authority outage fails admission closed.
- Company remaining shown is the authority's, with its age.

Libra cannot:

- Stop in-turn overshoot in hooks mode.
- Account for spend by processes that bypass Libra hooks, unless the
  authority's `spent_other` includes it.
- Protect against a same-user process editing config, the ledger or the
  connector (digests catch connector drift, not a running attacker), deleting
  the `enterprise` block, or rewriting the installation binding (a plain copy of
  a state dir is detected; a block-level image or VM clone is not).
- Verify cryptographically that responses come from the authority.
- Make an orphan expiry exact: it stays over-counted at the hold amount until
  amended (safe direction). A superseded expiry relies on Libra's own
  re-measurement by the later carrier record, the same as ADR-0026.
- Claim that the authority's own accounting is correct, or that a
  non-conforming authority is safe.

Guarantee label (proposed for the owner's release review, not final):
`admission-bounded-cooperative-authority-reserved`. No hard-cap claim.

Not covered in v0.0.5: Codex lanes (R5), the gateway-mode combination,
gauge-only enforcement, signed responses, token or request units, HTTP
transport, multiple pools per installation, a hard cap.
