# Corporate budget authority contract: `libra.corporate-budget/0.1`

Status: design contract for v0.0.5 (HORO-2570, [ADR-0027](../adr/0027-enterprise-budget-authority.md)).
Nothing here is implemented by the document slice; later slices build the
crate, daemon and CLI against it. Machine-readable schemas live in
[`schemas/corporate-budget/0.1/`](../../schemas/corporate-budget/0.1/).

An **authority** is the enterprise budget service that owns one pool's
balance. A **connector** is the approved executable that Libra spawns to talk
to that authority. This contract is the stdio interface between Libra and the
connector, plus the semantics the authority behind it must honour.

This capability is **separate from quota observation**
([`docs/quota-observation/`](../quota-observation/author-guide.md)). It never
feeds the HORO-1915 `ProviderSnapshot` arithmetic, and a quota-observation
registration is rejected by this loader (and the reverse).

## 1. Transport and framing

The transport is the quota-observation one-shot stdio runner
(`crates/quota-observation/src/runner.rs`, described for extension authors in
`docs/quota-observation/author-guide.md`, "Runtime contract"). This contract
adds no new framing. Per invocation:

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
  regardless of what was written. An authority-level refusal is reported as an
  error frame (section 5) with exit code 0, not as a non-zero exit.
- One deadline bounds start, write, read and exit together. On timeout the
  owned process group is killed. Worst case before return is
  `timeout_ms + 2 s` (`JOIN_GRACE` twice).
- `timeout_ms` is `100..=1500` for this capability (narrower than quota
  observation's `100..=10000`, so the worst case stays under the 5 s client
  timeout of the serial daemon).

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
| `transport` | `kind: oneshot_stdio`, absolute `executable`, fixed `args`, `environment` only `LANG`/`LC_ALL`. No PATH or workspace discovery |
| `timeout_ms` | `100..=1500` |
| `binding.authority_id` | Stable id of the budget service |
| `binding.pool` | `account_fingerprint` and `pool_alias` (PoolId = fingerprint/alias only) |
| `binding.unit` | `usd_cents` (only unit in v0.0.5) |
| `binding.amount_basis` | Settle basis label, for example `libra-list-price-equivalent-usd` |
| `binding.max_staleness_secs` | `1..=3600` |
| `binding.lease_secs` | At least 3600 (the local hold TTL) |
| `trust_mode` | Fixed `budget_authority` |
| `approval` | Executable, manifest and launch-tuple sha256, runtime-file digests, `endpoint_owner`, consent. All re-measured before **every** invocation; drift fails closed until reapproval |

The manifest digest covers the registration without its `approval` block, so
changing the binding forces reapproval. The registration directory is
`<state_dir>/corporate-budget/registrations/`, separate from quota
observation's.

## 3. Request

Schema: [`request.schema.json`](../../schemas/corporate-budget/0.1/request.schema.json).
Every request carries:

| Field | Meaning |
|---|---|
| `contract_version` | `libra.corporate-budget/0.1` |
| `op` | One of `describe`, `balance`, `reserve`, `settle`, `release`, `charge`, `get` |
| `installation_id` | Random UUID created once per Libra state dir at first registration, never reused |
| `pool` | `{account_fingerprint, pool_alias}` from the approved binding |
| `unit` | `usd_cents` |

Amounts are canonical unsigned decimal strings: `0` or `[1-9][0-9]*`, no sign,
no leading zero, no exponent, no float, value at most `i64::MAX` (the same
rules as quota-observation's `Quantity`). Libra never clamps or rounds.

Mutating ops carry `request_id`, Libra-generated and globally unique
(`<installation_id>:<uuid>`). **The authority's idempotency key is
`(installation_id, request_id)`**, applied within the op's own state machine
(see each op). A retry of the same intent reuses the same `request_id`; a new
turn gets a new one.

### Ops

| Op | Extra request fields | Success `result` | Semantics |
|---|---|---|---|
| `describe` | none | `capabilities{reserve,settle,release,charge,get}` (booleans), `accepted_bases[]`, `max_hold` | Reports what the authority supports. If any of `reserve`, `settle`, `release`, `charge` or `get` is false the registration cannot be the admission source: config is invalid. A gauge-only service belongs in quota observation. The envelope has no `balance` |
| `balance` | none | `{}` plus envelope `balance` | Read only. Used by refresh, never by admission as a grant |
| `reserve` | `request_id`, `amount`, `lease_secs`, `lane_ref` | `{decision:"granted", hold_ref, amount, lease_expires_at}` or `{decision:"denied", code}` with `code` in `insufficient`, `not_authorized`, `pool_closed`, `amount_too_large` | Atomic: grant only if `remaining >= amount`. Replay of the same `request_id` returns the original decision. Same id with a different `amount` or `lease_secs` is error `conflict`. `lane_ref` is an HMAC-SHA256 of the lane under an installation-local random key (0600 in the state dir), never a raw or bare-hashed session id |
| `settle` | `request_id` (of the reserve), `actual`, `usage_known`, `basis`, `pricing_version` | `{state:"settled", final, version}` | Exactly once per hold. `actual > amount` is accepted and recorded as an overrun, never clamped. Accepted after lease lapse (replaces the provisional lapse charge). Replay with the same `actual` returns the original; a different `actual` is `conflict` |
| `release` | `request_id` (of the reserve) | `{state:"released"}`, `{state:"already_final"}` or `{state:"unknown_request"}` | Idempotent. `unknown_request` counts as success. On a settled hold: `already_final`, no change. On a lapsed hold (provisional charge, never settled) it refunds the provisional charge; Libra sends this only for a hold it proved never started |
| `charge` | `request_id` (`<installation_id>:<row id>`), `amount`, `usage_known`, `basis`, `event_window_hint?` | `{state:"charged", version}` | Post-hoc spend (subagent transcript, SettleTail, unadmitted turn). **Never refused for lack of capacity**; may fail only for identity, binding or `conflict`. Idempotent |
| `get` | `request_id` | `{state, amount?, final?}` with `state` in `unknown`, `granted`, `denied`, `settled`, `released`, `lapsed` | In-doubt recovery. Read only. Required capability |

`usage_known` is a boolean: whether the amount came from measured usage or is
an estimate. `event_window_hint` is advisory (an RFC 3339 instant).

## 4. Response and Libra's per-field checks

Schema: [`response.schema.json`](../../schemas/corporate-budget/0.1/response.schema.json).
A success frame is `{contract_version, ok: true, op, envelope, result}`. The
`envelope` identifies the authority and the pool and, except for `describe`,
carries the balance. Libra verifies it field by field against the approved
binding before using any part of the result:

| Field | Meaning | Libra rule |
|---|---|---|
| `contract_version` | `libra.corporate-budget/0.1` | Exact match, else `incompatible` |
| `op` | Echo of the request op | Must match the request |
| `envelope.authority_id` | Stable id of the budget service | Must equal `binding.authority_id` |
| `envelope.pool` | `account_fingerprint`, `pool_alias` | Must equal the binding; mismatch is `wrong_pool` |
| `envelope.scope` | `{kind: org\|team\|project\|user, id, display}` | Display only; never inferred from a session id |
| `envelope.principal` | The authority's opaque view of this installation | Display and audit; never proves session membership |
| `envelope.unit` | `usd_cents` | Must match |
| `envelope.window` | `{id, kind: calendar_month\|fixed\|rolling\|opaque, start?, end?, time_zone?}` | Authority-owned; Libra never derives it |
| `envelope.balance` | `{limit, spent_settled, held_active, spent_other, remaining, version}` as decimal strings | `remaining == limit - spent_settled - spent_other - held_active`, else `invalid`. `remaining` may be negative (for example `"-123"`) to report an overrun. The other fields are unsigned canonical decimals |
| `envelope.balance.version` | Monotonic per (pool, window) | A lower version than the cached one is ignored for display. It never gates a grant |
| `envelope.as_of` | Authority clock, RFC 3339 | Display only. Freshness uses the **local** receipt time. More than 5 minutes ahead of local time prints a skew warning and gates nothing |

Three categories stay distinguishable and are never summed: provider
observations (quota observation, not in this path), corporate allocation and
authority-reported spend (`balance.*`, with `spent_other` covering non-Libra
sources), and Libra's own holds and settled usage on this installation (local
rows, shown as already included in the authority figures and never subtracted
from `remaining`).

## 5. Errors and retry

Any op may return `{contract_version, ok: false, error: {code, retry}}` with
exit code 0.

| `code` | Meaning | Typical `retry` |
|---|---|---|
| `unavailable` | Authority unreachable or overloaded | `later` |
| `unauthenticated` | Connector credential rejected | `never` until operator fixes it |
| `not_authorized` | Installation or principal not allowed on this pool | `never` |
| `wrong_pool` | Pool in the request is not one this authority serves | `never` |
| `conflict` | Same `request_id` replayed with different content | `never` |
| `invalid` | Malformed or inconsistent request | `never` |
| `incompatible` | Contract version not supported | `never` |
| `internal` | Authority-side failure | `later` |

`retry` is `never` or `later`. Libra stores and prints only the code, never raw
stderr or payload. Retry semantics in Libra:

- `later` and any connector-level failure (timeout, non-zero exit, malformed
  or over-cap output, trailing output, wrong pool or envelope check failure)
  leave the op `in_doubt`. Libra retries from its durable journal with
  exponential backoff capped at 15 minutes, reusing the same `request_id`.
- `never` is surfaced as an error and is not retried blindly. A `conflict` is
  never retried.
- One circuit breaker is shared by admission and the reconciler: after a
  failure no connector is spawned for 30 s, with exponential backoff.
- An `Admit` makes at most one connector call (`reserve`, or one `balance` for
  a new-turn renewal with a stale cache). A reconciler pass after a request
  makes at most one call. Larger drains (up to 8 ops) run only on heartbeat,
  the explicit `Reconcile` request, and daemon start.

## 6. Authority-side lease and lapse rule

Libra sends durations (`lease_secs`), never absolute deadlines, and tracks the
lease locally as `send_time + lease_secs` (conservative).

When `lease_secs` passes with no `settle` or `release`, the hold **lapses into
a provisional charge at its full amount**. This is conservative: the spend may
have happened on a crashed installation. A later `settle` finalizes it to
`actual`. A hold never lapses into a free release. `release` refunds a lapsed
hold only when Libra has proved the turn never started (in-doubt recovery); an
expired local hold that was never settled sends nothing, and a late local
settle later sends `settle`.

A hold belongs to the authority window in which it was granted: `settle` and
`charge`-with-hold go to that window. A `charge` with no hold uses the
authority's current window.

## 7. Conformance obligations of an authority

A conforming authority (behind its connector) MUST:

1. Make `reserve` atomic across all callers of the pool: grant only if
   `remaining >= amount`, so concurrent installations never over-grant
   `held_active + spent_settled + spent_other` beyond `limit` through grants.
2. Be idempotent on `(installation_id, request_id)` for `reserve`, `settle`,
   `release` and `charge`, returning the original decision on replay and
   `conflict` on a replay with different content.
3. Apply `settle` exactly once per hold, record an overrun without clamping,
   and accept `settle` after lapse.
4. Implement the lapse rule of section 6.
5. Never refuse `charge` for capacity.
6. Make `get` and `release` safe for in-doubt recovery, including
   `unknown_request` as success.
7. Return envelopes whose `authority_id`, `pool`, `unit` and balance identity
   match the binding, with a monotonic `balance.version`.
8. Authenticate callers and bind them to a pool and principal itself; Libra
   passes no credential.
9. Report `describe.capabilities` truthfully. A service that cannot satisfy
   items 1 to 6 reports the missing capability false and cannot be enabled as
   the admission source.

## 8. Libra failure behaviour

| Condition | Admit | Check (PreToolUse) | Reconciler | Status |
|---|---|---|---|---|
| No `shared-budget.json` | unchanged `not_configured` | unchanged | none | unchanged |
| Local file, no `enterprise` block | unchanged local path (byte-identical) | unchanged | not running | unchanged, no `enterprise` field |
| Registration missing, disabled, unapproved, digest drift, describe incapable or binding mismatch | deny `config_invalid` (detail names the cause) | deny-equivalent `config_invalid` | paused | `enterprise.connector_state` |
| Authority `denied: insufficient` | deny `authority_denied`; local hold released in the same request | none | none | remaining shown |
| Authority `denied: not_authorized` | deny `authority_denied` (detail `not_authorized`) | none | none | `last_error` |
| Timeout, non-zero exit, malformed, `wrong_pool`, `unavailable` | deny `authority_unavailable`; op stays `in_doubt`; local hold released; circuit opens for 30 s | lane with a live granted hold: `admitted`; else `authority_unavailable` | retries with backoff | `freshness: unavailable` |
| Cached balance older than `max_staleness_secs` | not consulted (authority decides at reserve) | live hold: admitted; else `authority_unavailable` | refresh | `freshness: stale`, age shown |
| Daemon unreachable | existing rule: deny at prompt, allow and log at PreToolUse | existing | none | existing |

Libra never falls back to the local cap alone or to unlimited when the
`enterprise` block is present.

## 9. Coordination rules

**Single owner.** The authority owns `limit`, `spent_*`, `held_active` and
`remaining`. Each installation is one client; no installation admits against a
number it computed. Another installation, another machine or a non-Libra
consumer is visible only through the authority's balance.

**Admission sequence (a new hold only).**

1. Local gate context plus enterprise configuration, registration and approval
   verification.
2. Local reserve against the installation ceiling. Denial is `cap_exhausted`
   with detail `local_ceiling`; the authority is not contacted.
3. In one ledger transaction with the grant, insert a journal op
   `{op: reserve, request_id, reservation_id, amount, state: pending}`.
4. Spawn the connector `reserve`.
5. `granted`: mark the op `acked`, update the cached balance, allow.
   `denied`: release the local hold, mark the op `rejected`, deny
   `authority_denied`. Unknown (timeout, crash, malformed, wrong pool): mark
   the op `in_doubt`, release the local hold, deny `authority_unavailable`.
   The turn never starts.

Renewal of a live hold needs no authority call, but only if that hold's
reserve op is `acked`. A live local hold whose op is `pending`, `in_doubt` or
missing is never renewed, reused or reported admitted; it is released locally
and the Admit takes the fresh-reserve path with a new `request_id`.

**In-doubt recovery.** Libra never assumes "not granted". The reconciler calls
`get(request_id)`: `granted` then `release` (the turn was denied locally);
`unknown`, `denied` or `released` then resolved; `lapsed` then `release`
(refunds the provisional charge, valid because the hold never started). A
daemon crash between steps 4 and 5 leaves the op `pending`; at start every
`pending` op becomes `in_doubt` and its local hold is released before the
socket accepts.

**Delayed settlement.** Stop, SubagentStop, SessionEnd settle locally as
today. A durable reconciler mirrors final local rows: a settled hold sends
`settle`; a charge row sends `charge`; a hold released after a grant sends
`release`; an expired never-settled hold sends nothing. Rows booked while the
`enterprise` block was not in force are never mirrored. Ops survive restarts;
nothing is dropped.

**Double-spend rules.** Concurrent claims are serialised by the authority's
atomic reserve; Libra's installation ceiling is extra and never relaxes it.
Retries reuse the `request_id`. Duplicate settlement is exactly-once per
`request_id`. Over-settlement is recorded as an overrun, `remaining` may go
negative, and later reserves are denied. Out-of-order replies are handled by
`balance.version`.

## 10. What Libra can and cannot guarantee

Can:

- No Libra-gated turn on any installation of the pool starts unless the
  authority granted a hold for it.
- Holds, settlements and charges reach the authority at least once and are
  applied exactly once (idempotent ids, durable journal).
- An authority outage fails admission closed.
- Company remaining shown is the authority's, with its age.

Cannot:

- Stop in-turn overshoot in hooks mode.
- Account for spend by processes that bypass Libra hooks, unless the
  authority's `spent_other` includes it.
- Protect against a same-user process editing config, the ledger or the
  connector (digests catch connector drift, not a running attacker).
- Verify cryptographically that responses come from the authority.
- Claim that the authority's own accounting is correct.

Guarantee label: `admission-bounded-cooperative-authority-reserved`. No
hard-cap claim.

Not covered in v0.0.5: Codex lanes (R5), the gateway-mode combination,
gauge-only enforcement, signed responses, token or request units, HTTP
transport, multiple pools per installation, a hard cap.
