# Enterprise shared budget: operator guide

Status: operator guide for v0.0.5 (HORO-2570,
[ADR-0027](../adr/0027-enterprise-budget-authority.md)). Guarantee label:
`admission-bounded-cooperative-authority-reserved`. No hard-cap claim.

**Read this first: what exists today.** This guide is written ahead of the
code. At the time of writing only the design is on `main`: ADR-0027, the
[wire contract](contract.md) and the JSON Schemas. The runnable sample
connector is in an open PR (#343, branch
`v0.0.5/HORO-2570/feat/sample_connector_service`, path
`examples/corporate-budget-connector/`); it is **not on `main` yet**. The
`enterprise` block, the `corporate-budget` command, and every enterprise line
in `shared-budget status`, `--json`, the statusline and `doctor` are
**specified here and land in later slices (P3 to P9)**. Nothing in this guide
may be read as saying those surfaces exist today. Each section marks what is
specified and not yet built. The slice-by-slice status is in
[`docs/acceptance/ACCEPTANCE-ENTERPRISE.md`](../acceptance/ACCEPTANCE-ENTERPRISE.md).

## 1. The model in one page

A company wants one shared budget, for example USD 500 a month, spent by many
developers across many machines. A local cap (ADR-0026) cannot do that: each
installation only sees its own ledger. So in enterprise mode:

- The company's **budget authority** (a service you own) is the only owner of
  the pool balance: `limit`, `spent_settled`, `held_active`, `spent_other`,
  `remaining`.
- Every Libra installation is one client. Before a Claude Code turn starts,
  Libra asks the authority to **reserve** a hold. The authority grants only if
  enough remains, atomically across all installations. If it denies or cannot
  be reached, the prompt is denied.
- After the turn, Libra mirrors what was actually spent (**settle**, **charge**,
  **release**) to the authority through a durable journal, at least once, applied
  exactly once by idempotent request id.
- Libra never computes company "remaining" itself. It shows the authority's
  figure with its age.

Libra talks to the authority only through a **private connector** that you
build and approve. Libra does not ship a connector for your service.

## 2. What you build, what Libra provides

| You build and operate | Libra provides |
|---|---|
| The **budget authority service**: owns the pool, authenticates callers, binds callers to a pool and principal, makes `reserve` atomic, implements idempotency, lapse and request-id fencing (contract section 7). | The `libra.corporate-budget/0.1` [wire contract](contract.md) and [schemas](../../schemas/corporate-budget/0.1/). |
| The **private connector**: a one-shot executable, one JSON request on stdin, one JSON response on stdout, exit 0. It translates the seven ops (`describe`, `balance`, `reserve`, `settle`, `release`, `charge`, `get`) to your service's API. | A launcher that spawns the **exact approved** connector per call, with a cleared environment, a hard timeout and size caps (the one-shot runner shared with quota observation). |
| The connector's **credential and network path** (TLS, proxies, secret store). The credential stays in the connector's own store; Libra passes none. | Approval by digest, re-measured before every call; admission, the durable journal, the reconciler, the cached balance and the fail-closed rules. |
| **Authorization policy**: who may draw on the pool. | The installation ceiling (a stricter per-installation cap), the local hold arithmetic, and the existing Claude Code hooks and pricing. |
| **Window and reset semantics** (calendar month, time zone, rolling). | Display of the authority's window. Libra never derives the company window. |

A service that can only report a balance (no atomic `reserve`) cannot be the
admission source. That belongs to read-only quota observation, which observes
and never enforces. There is no gauge-based enforcement in v0.0.5.

The sample at `examples/corporate-budget-connector/` (PR #343, not on `main`
yet) is a **test double plus reference connector**, not a template for a
production credential flow: Python 3 standard library, loopback HTTP only, a
fictional bearer token read from a 0600 file, and a fake authority service with
a USD 500 pool. It shows the shape of a connector and exercises the contract; it
is not a budget system. Its `README.md` documents its install and fault
injection.

## 3. Walkthrough: install, configure, approve, verify, rollback

Steps marked **(specified, lands in P9)** use the `corporate-budget` operator
command, which is not built yet. Their subcommand names are fixed by the design;
exact arguments are fixed by slice P9 and are deliberately not invented here.

### 3.1 Install the connector

1. Place the connector executable (or interpreter plus script) and its config in
   a stable, owner-only directory outside any repository, for example
   `/opt/<company>/libra-connector/` or `~/.local/libra-connector/`.
2. Give the connector its own credential in its own store, mode 0600. Libra
   never reads it and passes no credential or secret to the connector; the only
   environment is `LANG=C.UTF-8` and `LC_ALL=C.UTF-8`, working directory `/`.
3. Use **absolute paths** everywhere. There is no `PATH` or workspace lookup.
   A script connector registers the absolute interpreter as the executable and
   the script and config as fixed `args`.

With the sample (once PR #343 is on `main`): copy `connector.py` and your
`connector.json`, start the fake service with
`python3 fake_budget_service.py --state-file ./budget-state.json --token-file ./token`,
and follow the sample `README.md`.

### 3.2 Register (specified, lands in P9)

Author a registration from `registration.template.json` in the sample (or write
one against `schemas/corporate-budget/0.1/registration.schema.json`). The
fields that matter to an operator:

| Field | Rule |
|---|---|
| `binding.authority_id`, `binding.pool` (`account_fingerprint`, `pool_alias`) | What every response must match. A mismatch is `wrong_pool` and fails closed. |
| `binding.unit` | `usd_cents` only. |
| `binding.amount_basis` | The settle basis label, for example `libra-list-price-equivalent-usd`. Libra books list-price-equivalent USD, **not** your invoice. See section 8. |
| `binding.max_staleness_secs` | `1..=3600`. How old the cached balance may be before it shows as stale. |
| `binding.lease_secs` | `3600..=2678400`. After this long with no settle or release the authority lapses the hold into a provisional charge at the full amount. |
| `timeout_ms` | `100..=1500`. |
| `trust_mode`, `capability` | Fixed `budget_authority`, `corporate_budget_authority`. |

Registrations live in `<state_dir>/corporate-budget/registrations/`, separate
from quota observation's. Each loader rejects the other's files.

### 3.3 Approve (specified, lands in P9)

`corporate-budget approve` measures the connector executable sha256, the
manifest sha256 (the registration without its `approval` block, so any change
to the binding forces reapproval), the launch-tuple sha256 and the digests of
the runtime files (for a script connector, the script and config). It calls
`describe` and refuses the registration unless the authority reports **all** of
`reserve`, `settle`, `release`, `charge` and `get` as supported. The digests
are re-measured before **every** invocation; any drift fails closed until you
approve again.

### 3.4 Configure `shared-budget.json` (specified, lands in P6)

Add an `enterprise` block that holds only a reference to the approved
registration. The file keeps `schema_version: 1`.

```json
{
  "schema_version": 1,
  "monthly_cap_usd_cents": 200000,
  "time_zone": "America/New_York",
  "turn_hold_usd_cents": 1000,
  "enterprise": { "registration_id": "acme-ai-budget" }
}
```

- The `enterprise` block carries nothing but `registration_id`. The pool,
  authority, unit, staleness and lease are in the approved registration.
- `monthly_cap_usd_cents` and `time_zone` stay **required**. In enterprise mode
  the cap is an **installation safety ceiling**: the most this one installation
  should ever spend in a month. It is ANDed with the authority: it can only deny
  more, never grant. It is not a share or copy of the company allowance and is
  never derived from authority data. Do **not** set it to the company limit; that
  reads as a per-machine copy of the allowance. If you want no extra constraint,
  choose a high value. When the ceiling denies, the detail is `local_ceiling` and
  the authority is not contacted.
- `enterprise` together with `enforcement: "gateway"` is `config_invalid` in
  v0.0.5.
- `enterprise` together with the Codex marker: Codex lanes stay ungated and
  `doctor` raises an Error (section 9).
- The file rejects unknown fields. An older or rolled-back daemon that reads a
  file with an `enterprise` block reports `config_invalid` and denies; it never
  runs unlimited.

With no `enterprise` block, behaviour, wire bytes and ledger effects are the
unchanged local path.

### 3.5 Verify (specified, lands in P9 and P8)

- `corporate-budget verify` calls `describe` and `balance` only. It never
  reserves, so it spends nothing and is safe to run at any time.
- `corporate-budget inspect` reads the registration, approval and journal
  state without calling the connector.
- `libra-governor shared-budget status` and `doctor` report the connector state
  and the cached authority figures (section 4). They never spawn the connector.
- Then run one real prompt from Claude Code and confirm the authority recorded a
  grant and, after the turn, the settle.

### 3.6 Upgrade and rollback without rebuilding Core

The connector is a separate artifact. Core only measures its digests, so
changing the connector never requires rebuilding or replacing the Libra binary.

**Upgrade** (specified; the approval step is P9):

1. Install the new connector files beside the old ones. Do not overwrite.
2. Register the new revision and approve it (new digests).
3. Until you approve, calls against the changed files are refused (digest
   drift, `config_invalid`) and prompts are denied. That is the fail-closed
   behaviour, not an outage of Libra.

**Rollback:**

1. Re-point the registration at the previous connector files and approve again
   (or restore the previous registration and approval backup).
2. Because the authority owns all state and idempotency is by request id, a
   replayed request returns the original result; nothing is double-counted.

The Libra binary sha256 is the same before and after. The proof test for this
is specified in `ACCEPTANCE-ENTERPRISE.md` (requirement 4) and is not run yet.
The sample's own tests show the connector holds no state; they do not exercise
digest drift or reapproval, which need the P9 command.

**Rolling back Core itself** with an `enterprise` block still present: the older
daemon does not know the block and reports `config_invalid`. It fails closed.
Remove the block (a deliberate operator action) before running an older daemon
if you want the local path.

### 3.7 Disable and uninstall (specified, lands in P9)

`corporate-budget disable` stops consulting the connector for the registration;
`uninstall` removes it. Removing the `enterprise` block from
`shared-budget.json` returns the installation to the local path. This is an
operator action under the same-user trust boundary (section 7): `doctor` reports
an Error when the ledger shows enterprise mode was enabled but the block is
absent, and spend booked while the block is absent is **not** mirrored to the
authority. Do this deliberately and tell the authority owner.

## 4. How budget, spent and remaining will surface

**Specified here. These surfaces land in slice P8 (status, JSON, statusline,
`doctor`). They do not exist yet and must not be claimed.**

The company figures always come from the authority and are shown with their
age. They are kept apart from this installation's own holds and from the
installation ceiling, and are never summed.

| Item | Source | Where it will show |
|---|---|---|
| `limit` (budget) | Authority | status text and JSON, statusline |
| `spent_settled` | Authority | status text and JSON, statusline |
| `held_active` | Authority | status text and JSON |
| `spent_other` | Authority (spend it knows from non-Libra sources) | status text and JSON |
| `remaining` | Authority (`limit - spent_settled - spent_other - held_active`; may be negative after an overrun) | status text and JSON, statusline |
| `source` | `authority_id`, pool (`fingerprint/alias`), scope (org, team, project, user), window, basis | status text and JSON |
| `version`, `as_of`, `age_secs` | Authority balance version and clock; age is measured from **local** receipt time | status text and JSON |
| `freshness` | Libra: `fresh`, `stale`, `unavailable`, `never` | status text and JSON, statusline |
| `this_installation` | Local journal: open holds, unsynced settlements, in-doubt count, labelled "already included in authority figures" | status text and JSON |
| `installation_ceiling` | Local: the stricter per-installation cap | status text and JSON, labelled "not a share of the company allowance" |

**Status text.** In enterprise mode the text
output gets a "Company budget (authority)" section above the local section,
which is renamed "This installation (local journal)". The first line of the
company section names the source, so a reader can always tell authority
figures from local ones.

**JSON.** `libra-governor shared-budget status --json` gains an `enterprise`
object, absent when there is no `enterprise` block (so the no-enterprise output
is byte-identical). Fields: `registration_id`, `connector_version`,
`connector_state` (`approved`, `disabled`, `unapproved`, `digest_drift`,
`incapable`, `missing`), `authority_id`, `pool`, `scope`, `unit`, `basis`,
`window`, `authority{limit, spent_settled, spent_other, held_active, remaining,
version, as_of, age_secs}`, `freshness`, `this_installation`, `circuit`,
`last_error`, `guarantee` (the label), and `installation_ceiling`. The shape is
fixed by slice P8; field names above are the design and may be adjusted there.
`corporate-budget inspect --json` and `verify --json` are the operator-facing
equivalents.

**Statusline.** A segment of the form ` | co budget $153.45/$500 (31%)`,
with ` STALE 6m`, ` UNAVAILABLE` or ` WARN` appended when applicable. It is
unchanged when there is no `enterprise` block. The statusline reads only the
daemon's cached `Status`; it never spawns the connector.

**Stale and unavailable.** `stale` means the cached balance is older than
`max_staleness_secs`; `unavailable` means the last attempt failed (or the
circuit is open). In both cases the age is shown and a number is never
presented as current. Staleness never grants anything: the authority decides at
`reserve`.

## 5. Failure modes (all fail closed)

Under the `enterprise` block Libra never falls back to the local cap alone or
to unlimited. The authoritative table is
[contract section 5 and section 8](contract.md); the operator view:

| Condition | New prompt | Mid-turn tool call on a live acked hold | What to do |
|---|---|---|---|
| Authority denies (`insufficient`, `pool_closed`, `amount_too_large`, `not_authorized`, `request_fenced`) | Denied `authority_denied`; local hold released; op `rejected` | Unaffected | Budget exhausted or caller not authorized: raise the pool, fix authorization, or lower the turn hold for `amount_too_large`. `request_fenced` raises a doctor Error; the next prompt uses a fresh id. |
| Authority unreachable, timeout, non-zero exit, malformed, over-cap or trailing output, partial grant, echo mismatch | Denied `authority_unavailable`; op `in_doubt`; local hold released; circuit opens (no spawn for 30 s, exponential) | Admitted (the turn already holds an acked grant) | Restore the service. The reconciler resolves in-doubt ops by `get` then `release`; a reserve is never replayed. |
| `unauthenticated` | Denied `authority_unavailable`; doctor Error | Admitted if already held | Fix the connector's own credential. While it persists, recovery stalls and an orphan grant stays a provisional charge. |
| `wrong_pool` (envelope pool, authority id or unit differs from the approved binding) | Denied `authority_unavailable`; doctor Error; not retried | Admitted if already held | Connector or binding is pointed at the wrong pool. |
| `incompatible` contract version | Denied `config_invalid`; doctor Error | n/a | Align connector and Libra on `libra.corporate-budget/0.1`. |
| `conflict` on settle or charge | Spend stays in the journal as `rejected`, counted `unsynced_conflict`; hard alarm | n/a | Never retried blindly. Reconcile with the authority owner. |
| Registration missing, disabled, unapproved, digest drift, describe incapable, binding mismatch | Denied `config_invalid` (detail names the cause) | Deny-equivalent | Re-approve, or fix the registration. |
| Cached balance older than `max_staleness_secs` | Authority still decides at `reserve`; shown `stale` | Admitted if already held | Informational. A prompt with no acked hold is never admitted from a stale number. |
| Installation ceiling reached | Denied `cap_exhausted`, detail `local_ceiling`; authority not contacted | Unaffected | Raise the ceiling if intended. |
| Daemon unreachable | Prompt denied | Hook allows and logs, and only continues an already-admitted turn | Restart the daemon. Under the block, no new turn can start without daemon and authority admission. |

A hold is reused for a new turn only while its reserve is acknowledged and its
locally tracked lease (monotonic clock) has not elapsed. A restart or a
backward clock step counts the lease as elapsed.

## 6. Egress inventory: what Libra itself sends and spawns

- **Spawns:** only the approved connector, by absolute path, with the fixed
  argv from the registration, environment `LANG=C.UTF-8` and `LC_ALL=C.UTF-8`,
  working directory `/`, stderr discarded, a hard timeout (at most 1500 ms plus
  a 2 s grace) and size caps (16 KiB request, 64 KiB response). One call per
  new hold (`reserve`, or one `balance` to renew a new turn with a stale cache).
  The reconciler makes at most one call after a request and up to eight on
  heartbeat, the explicit reconcile request and daemon start. `describe` runs at
  approval and `verify`, not at admission.
- **Sends to the connector (stdin):** `installation_id` (a random UUID per state
  dir), request ids, the pool identity and unit from the binding, amounts,
  `lease_secs`, `usage_known`, `basis`, `pricing_version`, and `lane_ref`, an
  HMAC-SHA256 of the lane under an installation-local random key. A raw or
  bare-hashed session id is never sent.
- **Never sends:** prompt text, source, tool output, transcripts, file paths,
  model names or raw session ids. No credential or secret.
- **Network:** Libra's own binary opens no connection to the authority and Core
  gains no HTTP client (the egress static guard stays green and unloosened).
  Everything the connector does on the network is **the connector's egress**
  and your responsibility: destination, TLS, proxy, logging, and data-handling
  approval for the identifiers above.
- **Does not read:** the connector's credential store.

The central inventory row in [`docs/egress-inventory.md`](../egress-inventory.md)
is added with the sample slice (P10); this section is the operator statement
until then.

## 7. Trust boundary

Libra and the agent it governs run as the same OS user. A process of that user
can edit `shared-budget.json`, the ledger or the connector, delete the
`enterprise` block, clone a state directory, or stop the daemon. Approval
digests catch connector drift, not a live same-user attacker. Authority
responses are not cryptographically signed; their authenticity rests on the
approved connector. Cloning or restoring a state directory duplicates the
`installation_id`; run re-registration on the copy, which rotates it. These are
disclosed, not defended against.

## 8. Basis and overshoot

Libra settles **list-price-equivalent USD**, not your provider invoice. A
company that budgets on invoices will see drift. In hooks mode a turn can
cost more than its hold; the authority records the overrun as such and
`remaining` can go negative, after which new holds are denied. Spend by
processes that bypass Libra hooks is not counted unless the authority reports
it in `spent_other`.

## 9. What is not covered in v0.0.5

- **Codex.** The enterprise pool covers Claude Code sessions. Subagents are
  charged after the fact, not admitted. Codex lanes stay ungated (R5) and
  `doctor` raises an Error when the Codex marker and `enterprise` coexist.
- **Gateway mode.** `enterprise` with `enforcement = "gateway"` is
  `config_invalid`.
- **Real-customer validation.** Nothing here has run against a real enterprise
  budget service. Real auth, identity and pool membership, window and reset
  semantics, time zone, whether the company accepts list-price-equivalent USD,
  latency under load from a corporate network, whether `spent_other` is
  reported, data-handling approval for the identifiers above, and a real
  installed host are separate, unvalidated items. Evidence so far is limited to
  test-owned fixtures and the sample's loopback fake authority.
- Gauge-only enforcement, signed responses, token or request units, HTTP
  transport, multiple pools per installation, and a hard cap.

## See also

- [Wire contract](contract.md): ops, idempotency, lease, error table, authority
  conformance obligations.
- [ADR-0027](../adr/0027-enterprise-budget-authority.md) and
  [ADR-0026](../adr/0026-local-monthly-shared-budget.md).
- [Acceptance matrix](../acceptance/ACCEPTANCE-ENTERPRISE.md).
- [Release notes draft](../release-candidate-v0.0.5-enterprise-notes.md).
