# ADR-0027: Enterprise budget authority connector (HORO-2570)

## Status

Accepted for **v0.0.5 engineering** on the owner instruction of 2026-11-16,
which makes an enterprise-provided shared budget a **mandatory v0.0.5 release
gate** (criterion R11 in `docs/release-procedure-v0.0.5.md`). This ADR is the
design record; it is **not a release GO**, and tagging or publishing v0.0.5
stays a separate founder decision. Builds on
[ADR-0026](0026-local-monthly-shared-budget.md) (local monthly budget) and
[ADR-0023](0023-metered-shared-pool.md) (metered pool, HORO-1915 boundary).

**Implementation status.** This slice (P1) delivers documents and JSON
Schemas only: this ADR, `docs/corporate-budget/contract.md` and
`schemas/corporate-budget/0.1/`. Nothing described below as a behaviour is
built yet; later slices (P2 to P11) build it, and each states its own
evidence. Until they merge, treat everything here as design intent.

## Context

ADR-0026 gives one installation a local monthly cap. Its holds, settlements
and caps are SQLite arithmetic on one host for one OS user
(`this-host-this-os-user`). It has no cross-installation coordination: two
installations each admit the full cap against their own ledger. A company that
wants one pool shared by many developers needs a single owner of the balance.

Quota observation (ADR-0023, HORO-1915) cannot be that owner. It is read-only,
reports provider readings, and is forbidden from feeding admission.

The v0.0.5 requirement is therefore: the company's budget service holds the
balance, and Libra asks it before admitting spend.

## Decision

1. **A new, separate capability: the corporate budget authority connector.**
   It is an out-of-process, one-shot stdio connector with its own crate,
   registration, manifest, approval record and CLI noun. It is never the
   quota-observation registration. Its capability discriminator is
   `corporate_budget_authority` and its trust mode is `budget_authority`;
   each loader rejects the other's files.
2. **The authority is the only owner of the pool balance.** Libra
   installations call `reserve`, `settle`, `release` and `charge` through the
   connector with idempotent request ids. Libra never computes company
   remaining itself and never admits against a number it derived.
3. **Wire contract `libra.corporate-budget/0.1`.** Seven ops (`describe`,
   `balance`, `reserve`, `settle`, `release`, `charge`, `get`), one request
   frame in and one response frame out, same transport and framing as the
   quota-observation one-shot stdio runner. Specified in
   `docs/corporate-budget/contract.md`; schemas in
   `schemas/corporate-budget/0.1/`.
4. **Libra keeps its measurement half unchanged.** Local
   `shared_pool_reservations`, turn holds, Stop/SubagentStop/SessionEnd
   pricing, watermarks and prompt mapping stay as they are. Libra adds a
   synchronous authority `reserve` at prompt admission (after the local hold
   is granted, with a compensating local release on denial), a ledger journal
   of every authority request id, a bounded reconciler that mirrors final
   local states to the authority, and a cached authority balance that
   `Status`, the statusline and doctor show with its age and never spawn the
   connector for.
5. **Selector.** A new `enterprise` block in `shared-budget.json` that holds
   only a registration reference. The file uses `deny_unknown_fields`, so an
   older or rolled-back daemon reports `config_invalid` and fails closed.
   With no `enterprise` block the local path is byte-for-byte unchanged.
6. **Fail closed.** With the block present, Libra never falls back to the
   local cap alone or to unlimited. An authority denial, timeout, malformed
   or mismatched response denies the prompt.
7. **Installation ceiling.** `monthly_cap_usd_cents` stays required in
   enterprise mode and means a stricter per-installation safety ceiling ANDed
   with the authority. It never adds allowance, is not a share of the company
   allowance, and is never derived from authority data.

### Guarantee label

`admission-bounded-cooperative-authority-reserved` (proposed for the owner's
release review, not final).

Meaning, **given a conforming authority** (contract section 7): no Libra-gated
turn on any installation of the pool starts unless the authority granted a
hold for it; holds, settlements and charges reach the authority at least once
and are applied exactly once; an outage fails admission closed. A hold is
reused for a new turn only while its reserve is acknowledged and its locally
tracked lease has not elapsed; a lapsed lease never authorizes a new turn. An
in-doubt reserve is never replayed after the turn was denied; it is recovered
by `get` then `release`, and the authority fences the id so a late reserve
cannot become an orphan grant. An expired local hold is classified: a
superseded one (a later final record in the lane re-measured it) is mirrored as
a zero-amount `settle(seq=1, basis="local_expiry")`; an orphan one sends
nothing and the authority's provisional full-hold charge stays, over-counted
at the hold amount until amended (safe direction, never a free release). The
lease is tracked on a monotonic clock; a restart or backward clock step counts
it as elapsed. **No hard-cap claim is made.** In hooks mode a turn can
overshoot its hold (ADR-0026 label); the authority records the overrun and
`remaining` may go negative. Release text uses only this label.

## Boundaries

- **Separate from read-only quota observation.** No shared registration type,
  directory, approval or CLI. Quota observation stays observation-only and its
  published 0.x contract does not change.
- **HORO-1915 untouched.** The corporate module never references
  `quota_observation`, never calls `ingest_pool_provider_snapshot`, and never
  passes `CapacitySource::ProviderSnapshot`. The static guard
  `crates/daemon/tests/metered_pool_no_production_feed.rs` is extended, not
  loosened.
- **Local path unchanged.** With no `enterprise` block, wire bytes, ledger
  effects and public output are identical to today; a golden proves it.
- **Shared runner.** The corporate crate uses the shared `oneshot-runner`
  crate extracted by slice P2 and never references `quota_observation`;
  slice P4 adds parity tests and duplicates no spawn-lock or process-group
  logic.
- **Egress.** Core gains no HTTP client (the egress static guard stays green).
  The connector owns its own network egress and its own credential; Libra
  passes it none (only `LANG`/`LC_ALL`). The inventory row records this.
- **Same-user trust boundary.** Config, ledger and connector can be altered by
  a running process of the same OS user. Approval digests catch connector
  drift, not a live same-user attacker. Response authenticity rests on the
  approved connector, not on a signature. Deleting the `enterprise` block
  is a same-user action: doctor reports an Error when the ledger shows
  enterprise mode was enabled, and rows booked while the block is absent are
  not mirrored (disclosed). The installation id is bound locally to its
  state directory (inode and birth time of `corporate-budget/`, never sent). A
  copied, restored or cross-volume-moved directory is refused
  (`installation_cloned`): it admits nothing and sends nothing under the
  original id. `rotate-installation-id --abandon-copied-ops` gives it a new id
  and lane key and abandons its copied owed operations locally
  (`abandoned_clone`); they belong to the original, which mirrors them. A
  restored backup or a migration whose original is gone is treated the same
  way, so spend owed by it stays unmirrored (disclosed). A same-user process
  can rewrite or delete the binding, and block-level copies (disk image, VM
  clone, filesystem send) keep inodes; both are disclosed, not defended. A
  copy made before the original was first bound binds itself on its first
  start, and where the filesystem gives no birth time the check is inode-only;
  both are disclosed. Operations abandoned by a copy that held live holds can
  leave the authority under-reporting that spend (an abandoned settle is
  replaced by the original's own `local_expiry` or settle). The
  daemon re-runs the connector path trust check before every spawn and on
  Check and Admit.
  Under the block no new turn can start without daemon and authority
  admission; the hook's "daemon unreachable, allow and log" only continues an
  already-admitted turn.

## Not covered

These are explicitly **not** provided in v0.0.5 and must not be claimed:

- **Codex.** R5 keeps the Codex budget gate off. Codex lanes stay ungated and
  disclosed; doctor reports an Error when the Codex marker and `enterprise`
  coexist.
- **Gateway-mode combination.** `enterprise` with `enforcement = "gateway"` is
  `config_invalid`.
- **Gauge-only enforcement.** A service that cannot `reserve` stays on
  quota observation (observed, not enforced). Libra never builds
  gauge-based admission.
- **Signed authority responses.**
- **Token or request units.** Only `usd_cents`.
- **HTTP transport.** Only one-shot stdio.
- **Multiple enterprise pools** per installation.
- **A hard cap.**
- **Spend that bypasses Libra hooks**, unless the authority reports it in
  `spent_other`.

## Consequences

- Concurrent admission across installations is serialised by the authority's
  atomic `reserve`, not by Libra.
- Each new hold spawns the connector inside the serial daemon accept loop.
  Bounds: connector `timeout_ms <= 1500`, a shared 30 s circuit breaker, and at
  most one connector call per request. The 5 s client-timeout bound holds for
  one request on an idle serial daemon; requests queue behind a slow connector
  call, so under an authority brown-out a queued request can hit the 5 s
  timeout, which fails closed (safe, poor UX). Latency is measured in the release evidence.
- Libra settles list-price-equivalent USD, not billed USD; a company budgeting
  on invoices will see drift. This is disclosed and is a real-customer item.
- The v0.0.5 candidate SHA resets and release criterion R11 is added. `SKIP` is
  not `PASS`.
- Every Admit outcome, including every error and denial code, denies the
  prompt (contract section 5); there is no fail-open path under the block.
- A `conflict` on a settle or charge is an operator-visible alarm (doctor
  Error, `unsynced_conflict`), never silently dropped.
- Two constraints are visible in enterprise mode (authority and installation
  ceiling); a distinct `local_ceiling` deny detail and label keep them apart.

## Rejected alternatives

- **Extend quota observation with a budget trust mode.** Changes a published
  read-only contract and invites the HORO-1915 feed the ban exists to prevent.
- **Gauge-based admission from a balance reading.** Every installation admits
  the same money against a stale gauge: the double-spend and wedge trap
  HORO-1915 rejected.
- **Local cap equal to the company limit on each machine.** A per-machine copy
  of the allowance, not a shared pool.
- **Mutually exclusive local cap and enterprise source** (a journal-only
  `CapacitySource::AuthorityGranted`). More code across about 13
  `monthly_cap_usd_cents` uses; deferred.
- **HTTP client in Core.** Breaks the egress boundary of ADR-0026.
- **Lapse into a free release.** A crashed installation may already have
  spent; an expired hold lapses into a provisional full-amount charge.
- **Display-only enterprise mode.** Belongs in quota observation.

## Not decided here

Release GO/NO-GO, Codex coverage (conflicts with R5), real-customer
validation of a production authority (auth, window and reset semantics,
settle basis, latency under load, data-handling approval), and any change to
the ADR-0023 production-feed ban.
