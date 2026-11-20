# Enterprise shared budget: operator guide

Guarantee label: `admission-bounded-cooperative-authority-reserved`. Not a hard
cap. Design: [ADR-0027](../adr/0027-enterprise-budget-authority.md). Wire
format, retry rules, lease rules and failure table:
[contract.md](contract.md) (this guide links to it and does not repeat it).
Claim-by-claim status: [ACCEPTANCE-ENTERPRISE.md](../acceptance/ACCEPTANCE-ENTERPRISE.md).

**Verification status.** This guide was checked against the code at
`a36196d` (integration branch `v0.0.5/HORO-2570/feat/enterprise_integration`)
by reading it. No end-to-end run, no golden journey and no integration test run
at `a36196d` exists yet; see the acceptance matrix for what was executed and at
which head. Treat the behaviour below as implemented and unit-tested, not as
release-proven.

**What you need.** Your own budget authority service and a connector program
for it (a one-shot executable that speaks the contract over stdio). Libra ships
the contract and JSON Schemas (`schemas/corporate-budget/0.1/`), not a connector
for any real service. A runnable sample connector is a separate PR (#343) and
is not part of this tree.

## 1. How it works, in four lines

- The authority owns the pool balance. Libra never computes the company
  remaining and never falls back to the local cap alone or to unlimited while
  the `enterprise` block is present.
- Before a Claude Code turn starts, the daemon journals a `reserve` and asks
  the authority synchronously. No grant, no turn.
- Settle, release and post-hoc charge are mirrored from a durable journal, at
  least once, applied once by request id.
- Libra's `monthly_cap_usd_cents` stays required and keeps acting as a
  per-installation ceiling (`cap_exhausted`, denied locally without asking the
  authority). It is not your share of the company pool.

## 2. Files and places

All under the state directory (`$LIBRA_GOVERNOR_STATE_DIR`, else
`$XDG_STATE_HOME/libra-governor`, else `~/.local/state/libra-governor`).

| Path | Mode | What |
|---|---|---|
| `shared-budget.json` | 0600 expected (looser is noted, not refused) | Holds the `enterprise` block |
| `corporate-budget/` | 0700 | Enterprise home |
| `corporate-budget/registrations/<id>.json` | 0600 | One registration per file; `<id>` is 1..=128 of `[A-Za-z0-9._-]`, not starting with `.` |
| `corporate-budget/installation_id` | 0600 | Random UUID, created by `register`, or by the first admission |
| `corporate-budget/lane_key` | 0600 | HMAC key behind the `lane_ref` the authority sees; created by the first admission; the daemon refuses it (`lane_key_permissions`) if group- or world-readable |

Symlinks in place of the home or registrations directory are refused
(`path_is_symlink`). Do not copy or restore a state directory onto a second
host: both would share one `installation_id`. Run section 7 on the copy.

## 3. End-to-end flow

### 3.1 Register

The CLI writes a registration (enabled, unapproved). It does not run the
connector.

```bash
libra-governor corporate-budget register \
  --registration-id acme-ai-budget \
  --connector-id acme-budget --connector-version 1.0.0 \
  --executable /opt/acme/bin/budget-connector \
  --arg --config --arg /opt/acme/etc/connector.json \
  --runtime-file /opt/acme/etc/connector.json \
  --authority-id acme-budget-service \
  --pool-fingerprint acme-corp --pool-alias ai-budget \
  --amount-basis libra-list-price-equivalent-usd \
  --endpoint-owner "Acme platform team" \
  --consented-by "Jane Doe, CFO delegate" \
  --consent-reference "CHG-1234 2026-11-20"
```

Optional: `--max-staleness-secs` (default 300, range 1..=3600), `--lease-secs`
(default 7200, range 3600..=2678400), `--timeout-ms` (default 1500, range
100..=1500). `--arg` and `--runtime-file` repeat; `--runtime-file` paths are
digested at approval, so list every file the connector reads that you want
drift-checked. Fixed by the CLI: unit `usd_cents`, environment
`LANG=C.UTF-8 LC_ALL=C.UTF-8`, transport `oneshot_stdio`. The executable path
must be absolute. Only one enabled registration per pool is allowed
(`registration_conflict`), and an existing id is never overwritten
(`registration_exists`). Output: `registered <id> (unapproved); next: ...`.

### 3.2 Approve (two steps by design)

```bash
libra-governor corporate-budget approve acme-ai-budget
# prints the measurement and "measurement fingerprint: <hex>", writes nothing, exit 3
libra-governor corporate-budget approve acme-ai-budget --yes --expect <fingerprint>
```

`approve` measures the executable, manifest and launch-tuple digests and every
runtime file itself (a digest is never taken from a flag), runs one `describe`
against the connector, and prints: connector id/version, executable path (with
its canonical path if a symlink is involved), argv, the three digests, the
fingerprint, the binding it would bind, the capability gate result
(`reserve settle release charge get` must all be true and the registration's
`amount_basis` must be among the accepted bases), accepted bases, max hold and
the authority's scope. Read the executable path and digests; this is the
consent step. `--yes` without a matching `--expect` writes nothing. If the
connector changed between preview and confirmation you get
`identity_changed_since_preview` or `identity_changed_during_approval`; run it
again from the preview. The connector is refused (`executable_untrusted`) if the
executable or a runtime file is not a regular file, is setuid/setgid,
world-writable, or sits under a world-writable non-sticky directory.

Check the result without running the connector: `corporate-budget show <id>`
reports `identity: ok` or `drift: ...` and `trust: ok` or `untrusted: ...`.
To exercise the authority: `corporate-budget test <id> [--json]` sends one
`describe` and one `balance` and prints the figures. It never sends `reserve`,
`settle`, `release` or `charge`.

### 3.3 Turn the block on

The CLI has no command that edits `shared-budget.json`. Add the block by hand;
the daemon re-reads the file on every request, so no restart is needed:

```json
{
  "schema_version": 1,
  "monthly_cap_usd_cents": 50000,
  "time_zone": "UTC",
  "enterprise": { "registration_id": "acme-ai-budget" }
}
```

The block holds only `registration_id` (unknown fields are rejected). It cannot
be combined with `"enforcement": "gateway"`; that makes the file invalid and
every prompt is denied `config_invalid`. Then start (or keep) the daemon,
`libra-governor daemon run`, and run `libra-governor doctor`.

Name note: `corporate-budget enable` and `disable` flip the **registration's**
`enabled` flag, not the `enterprise` block. Both clear the approval (the
manifest digest covers `enabled`), so run `approve` again after `enable`.

### 3.4 Run

Each prompt on any installation of the pool is admitted only after the
authority granted a hold. A new turn on an existing lane reuses its hold only
while the hold's reserve was acknowledged under this installation id, the local
lease (`lease_secs`, counted on a monotonic clock from before the send) has not
elapsed, and a fresh cached balance covers the turn hold (else one `balance`
call). Otherwise it reserves again with a new request id. A daemon restart
counts every lease as elapsed. `PreToolUse` admits only a lane that holds an
acknowledged hold; there is no local-only admit.

Background work: every 60 s (up to 12.5% jitter) while the block is in force the
daemon asks itself for a reconcile pass of at most 2 connector calls, starting
no new call after 3 s. A pass that stalls (open breaker, unusable registration,
or only failures) doubles the wait, up to 15 minutes; a pass with headway resets
it. The daemon also drains up to 8 ops at start, and runs one bounded
reconcile call after each settle, charge or tail request. The circuit breaker
is shared with admission: after a failure no connector is spawned for 30 s,
doubling per consecutive failure up to 15 minutes, then one probe call.

### 3.5 Observe

```bash
libra-governor shared-budget status          # human
libra-governor shared-budget status --json   # .enterprise object
libra-governor doctor [--json]
```

None of these spawns the connector; they read the ledger and daemon memory.
Under the block the local cap, settled, held and remaining figures are this
host's bookkeeping, not the company balance; the "Enterprise authority" section
shows the authority's figure, its window, `as_of`, answer age and freshness.

`enterprise` JSON fields: `guarantee`, `registration_id`, `connector_state`
(`ready`, `unusable` with the cause in `connector_detail`, or `busy` when an
admission or reconcile held the runtime and the read did not wait),
`installation_id`, `breaker_open`, `consecutive_failures`, `freshness`
(`fresh`; `stale` when older than `max_staleness_secs`; `unavailable` when no
balance is cached since the daemon started, or when `busy`),
`max_staleness_secs`, `balance` (`window_id`, `limit`, `spent_settled`,
`held_active`, `spent_other`, `remaining`, `version`, `as_of`, `age_secs`; in
USD cents; may be negative), `unresolved_reserves`, `mirror_backlog`,
`mirror_backlog_oldest_age_secs`, `mirror_backlog_unjournalled`,
`rejected_ops`, `orphan_expiries` (`count`, `oldest_age_secs`, `amount`),
`not_covered`.

Statusline segment (legacy statusline, see [statusline.md](../statusline.md)):

| Text | Meaning |
|---|---|
| `budget company $450.25 left (42s)` | Authority's remaining and answer age |
| `... left (stale 12m)` | Older than `max_staleness_secs`; ` WARN` appended |
| `budget company: unavailable WARN` | No answer cached since daemon start, or status read was `busy` |
| `budget company: registration unusable WARN` | Registration missing, disabled, unapproved or unreadable |
| ` · breaker open` | Circuit breaker open; ` WARN` appended |
| ` · backlog N` | Mirror ops plus in-doubt reserves owed to the authority |
| ` WARN` also | A rejected op, a backlog item older than 15 minutes, or one not yet journalled |

### 3.6 Rotate the installation id

Needed after cloning a state directory or to start a fresh idempotency
namespace. The daemon must be stopped first.

```bash
libra-governor daemon stop
libra-governor corporate-budget rotate-installation-id
libra-governor daemon run
```

It first drains everything owed under the old id (recovers in-doubt reserves,
mirrors settle/release/charge), then switches the ledger's enterprise mode off
for the old id and writes the new UUID atomically. It leaves the id unchanged and
fails with: `rotate_refused_daemon_running`, `rotate_refused_not_enterprise`
(no valid `enterprise` block), `ledger_missing`, `rotate_refused_undrained`
(detail: an active hold still booked under the id; authority unreachable or
backing off; too many passes; or an expired hold not yet settled or
superseded), or `rotate_failed`. Wait for active turns to end and retry.

### 3.7 Disable, and removing the block

- Stop new enterprise admissions on purpose: `corporate-budget disable <id>`.
  Every prompt is then denied `config_invalid` (`registration_disabled`); that is
  a stop, not a fallback to the local cap.
- **Removing the `enterprise` block returns the pool to local-cap-only
  admission.** It is the one way to run without the authority and it is a
  same-user edit Libra cannot prevent. On the next request or reconcile the
  daemon switches the ledger's enterprise mode off and tags charges so none
  booked while the block was on is lost. Spend booked while the block is absent
  is never mirrored: the company budget will not see it. `doctor` reports
  `enterprise_mode_orphaned` (Error) while the ledger says enterprise but the
  file is valid without the block, until the daemon restarts or the block is
  restored.

## 4. What a failure looks like

Prompt denials (the hook shows the text; nothing was charged and no turn
started). The detail in parentheses is the stable code to search for.

| Message starts | Reason | Typical detail codes | Do |
|---|---|---|---|
| `Libra enterprise budget: the budget authority refused this prompt (..)` | `authority_denied` | `insufficient`, `not_authorized`, `pool_closed`, `amount_too_large`, `request_fenced` | `insufficient`: the pool is spent; raise it at the authority. `amount_too_large`: lower `turn_hold_usd_cents`. `not_authorized`: fix the connector credential or the principal's pool membership at the authority. `request_fenced`: next prompt uses a fresh id |
| `Libra enterprise budget: the budget authority is unavailable or has no acknowledged hold for this lane (..)` | `authority_unavailable` (fails closed, never local) | `circuit_open`, `runtime_busy`, `no_acked_hold`, `unavailable`, `unauthenticated`, `wrong_pool`, `conflict`, `invalid`, `internal`, `connector_failure` | Check the connector and authority endpoint; run `corporate-budget test <id>`; `doctor` |
| `Libra shared budget file is invalid (..)` | `config_invalid` | `registration_missing`, `registration_disabled`, `registration_unapproved`, `registration_unreadable`, `approval_drift`, `registration_invalid`, `request_invalid`, `incompatible`, `identity_unwritable`, `identity_unreadable`, `installation_unregistered`, `installation_id_invalid`, `lane_key_invalid`, `lane_key_permissions`, `identity_invalid:<code>` | Fix the file or registration, or re-approve (section 5) |
| `Libra shared monthly budget exhausted: ...` | `cap_exhausted` | none | Local per-installation ceiling reached; raise `monthly_cap_usd_cents` (applies to the next prompt) |
| `... daemon unreachable ...` | hook-side | none | Start the daemon. A turn already admitted continues; no new turn can start |

`corporate-budget` command failures print one line to stderr,
`corporate-budget: error: <code>: <detail>`, with connector text stripped of
control characters and cut. Exit codes: 0 ok, 1 failure, 2 usage, 3
confirmation required. Common codes: `registration_missing`,
`registration_exists`, `registration_conflict`, `registration_disabled`,
`registration_invalid`, `invalid_registration`, `executable_untrusted`,
`measurement_failed`, `capability_gate_failed`, `describe_failed`,
`call_failed`, `confirmation_required`, `lock_unavailable`,
`registration_unwritable`, `path_is_symlink`, `no_state_directory`.

## 5. Troubleshooting by `doctor` finding

`doctor` exits 1 if any finding is an Error. Enterprise findings appear only
when the file carries the block (except `enterprise_mode_orphaned`).

| Finding id | Severity | Meaning and fix |
|---|---|---|
| `enterprise_registration` | Error | Directory missing/unreadable/holds an invalid file; no registration with that id; disabled; or unapproved. Every prompt is denied `config_invalid`. Fix the file, or run `register`/`enable` then `approve`. (Its text for a disabled registration says to set `"enabled": true`; use `corporate-budget enable <id>`, then `approve`.) |
| `enterprise_connector_digest` | Error / Warn | Error: connector, manifest, launch tuple or a runtime file changed or cannot be read since approval (`approval_drift`): review the change, `approve` again. Warn: not checked, no usable registration. Measured from disk; the connector is not run |
| `enterprise_installation_id` | Warn | Missing (created by the first admission), or mode readable by others: `chmod 600`. Error if not a regular file or not inspectable |
| `enterprise_lane_key` | Error / Warn | Mode readable by others: Error, prompts denied until `chmod 600`. Warn while not yet created. Error if not a regular file |
| `enterprise_runtime` | Warn | Daemon did not answer, did not report enterprise state (restart it after upgrading), or was busy: runtime checks below were not made. Run again |
| `enterprise_breaker` | Error when open | Open after N consecutive failures: new prompts are denied `authority_unavailable`. Fix the connector/endpoint; one probe is allowed after the backoff |
| `enterprise_balance` | Warn | Cached balance older than `max_staleness_secs`, or none cached since start (normal before the first admission) |
| `enterprise_backlog` | Warn | Journalled op older than 15 minutes, any not yet journalled, or an in-doubt reserve: the reconciler retries; check the connector and breaker |
| `enterprise_rejected` | Warn | Op(s) refused for good by the authority (conflict or final mismatch); the pool does not reflect them. Review with the authority's operator; they are never retried |
| `enterprise_orphan_expiries` | Warn | Expired holds the authority counts at the full hold amount (over-counted, the safe direction) until re-measured or amended |
| `enterprise_mode_orphaned` | Error / Warn | Ledger says enterprise mode is on but the file has no block: Error when the file is valid (local admission is running; re-add the block or restart the daemon), Warn when the file is invalid or absent |
| `enterprise_limits` | Ok | The guarantee label and the not-covered list |

## 6. The honest guarantee and its limits

Given a conforming authority (contract section 7), a Libra-gated Claude Code
turn on any installation of the pool starts only if the authority granted a
hold for it, an outage denies new prompts, and the company remaining shown is
the authority's with its age. Contract section 10 owns the full list. In short,
**it is not a hard cap**:

- Spend inside a running turn is not stopped; the authority records an overrun
  and `remaining` can go negative, after which new holds are denied.
- Spend that bypasses Libra hooks is not counted unless the authority's
  `spent_other` includes it. Subagents are charged after the fact, not admitted.
- Same-user trust boundary: a process of the same OS user can edit
  `shared-budget.json`, the ledger or the connector, delete the block, clone the
  state directory or stop the daemon. Digests catch connector drift, not an
  attacker. Responses are not signed.
- Amounts are Libra's list-price-equivalent estimates (or flat holds), not your
  invoice.
- An orphan expiry stays over-counted until amended. Libra cannot vouch for the
  authority's own accounting.

**Not covered in v0.0.5.** Codex lanes: they keep the local path and never reach
the authority (`a_codex_lane_stays_local_and_never_reaches_the_authority`).
ADR-0027 says `doctor` should raise an Error when the Codex marker file and the
block coexist; the code at `a36196d` does not, so it does not, and you must not
rely on `doctor` to warn you. Also not covered: gateway mode (the combination is
rejected), a hard cap, signed responses, token or request units, HTTP transport,
more than one pool per installation. No real company authority has been
exercised; evidence is limited to test fixtures and a loopback fake.

## 7. Connector upgrade and rollback

No rebuild or reinstall of `libra-governor` is involved; the connector is an
external file.

1. Replace the connector (or a declared runtime file). From this moment every
   prompt is denied `config_invalid` / `approval_drift`; `show` prints `drift:`.
2. `corporate-budget approve <id>`, read the new digests, then `--yes --expect`.
   Approval is re-measured before every connector spawn, so no daemon restart is
   needed.
3. Roll back by restoring the previous files; the old approval digests match
   again only if the bytes are identical, otherwise approve again.

The sample proof of "unchanged Core binary sha256 across upgrade and rollback"
is planned (golden journey) and has not run.

Upgrading Libra itself: restart the daemon, then confirm
`shared-budget status --json` contains an `enterprise` object; `doctor` warns
(`enterprise_runtime`) when the running daemon does not report enterprise state.
Downgrading Libra while the ledger says enterprise mode is on has not been
tested; remove the block first (section 3.7) and accept that spend booked while
it is absent is not mirrored.
