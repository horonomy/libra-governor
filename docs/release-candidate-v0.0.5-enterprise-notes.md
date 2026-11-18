# Libra Governor v0.0.5: enterprise shared budget (release-notes section, DRAFT)

**Draft for the owner's release review. Not a release GO.** Tagging and
publishing v0.0.5 is a separate founder decision. This section may be pasted
into `docs/release-notes/v0.0.5.md` only after R11 in
`docs/release-procedure-v0.0.5.md` is met at the final SHA, and every
sentence below must then be re-checked against what was actually tested. As
of this draft the enterprise feature is **not implemented end to end**: only
the design (ADR-0027, wire contract, schemas) is on `main`. The status of each
slice is in [`docs/acceptance/ACCEPTANCE-ENTERPRISE.md`](acceptance/ACCEPTANCE-ENTERPRISE.md).

## Enterprise shared budget (preview)

Guarantee label: **`admission-bounded-cooperative-authority-reserved`**.

If your company runs a budget authority service and you build a private
connector for it, Libra can draw every Claude Code turn on every installation
from one shared company pool held by that service. **While the Libra daemon,
hooks and the approved connector are running correctly, and given an authority
that meets the contract's conformance obligations**, a Claude Code turn starts
only if the authority granted a hold for it; if the authority denies, errors,
times out or answers inconsistently, the prompt is refused. Settlements,
post-hoc charges and releases are mirrored to the authority from a durable
journal and applied once by idempotent request id. The company figures Libra
shows are the authority's, with their age.

**This is a Cooperative Preview, not a hard spending cap.** In-turn overshoot is
possible; the authority records an overrun and `remaining` can go negative,
after which new holds are denied.

### What it is and is not

1. **Admission-bounded (cooperative).** A new hold needs an authority grant.
   Nothing stops spend inside a running turn.
2. **The authority owns the balance.** Libra never computes company remaining and
   never falls back to the local cap alone or to unlimited when the `enterprise`
   block is present.
3. **Libra-accounted amounts, not your invoice.** Amounts are list-price-equivalent
   USD estimates (or flat holds). A company that budgets on invoices will see
   drift.
4. **The connector is yours.** Libra ships a contract and a sample test double,
   not a connector for any real service. The connector's credential, network
   path and egress are the operator's.
5. **Same-user trust boundary.** Libra and a governed agent run as the same OS
   user. A process of that user can edit the config or ledger, delete the
   `enterprise` block, clone a state directory or stop the daemon. Approval
   digests catch connector drift, not a live attacker. Authority responses are
   not signed.
6. **Installation ceiling.** `monthly_cap_usd_cents` stays required and acts as a
   stricter per-installation ceiling. It is not a share of the company allowance.
7. **Spend that bypasses Libra hooks** is not counted unless the authority
   reports it as `spent_other`.

### Not covered in this release

- **Codex.** The enterprise pool covers Claude Code sessions. Subagents are
  charged after the fact, not admitted. Codex lanes stay ungated, and `doctor`
  reports an Error when the Codex marker and `enterprise` coexist.
- **Gateway mode.** `enterprise` with `enforcement = "gateway"` is rejected as
  `config_invalid`.
- **Real-customer validation.** Not done. No real enterprise budget service,
  real identity or authorization, real window or reset semantics, real
  latency under load, or real installed host has been exercised. Evidence is
  limited to test-owned fixtures and a loopback fake authority.
- A hard cap, gauge-only enforcement, signed authority responses, token or
  request units, HTTP transport, and more than one enterprise pool per
  installation.

### What was tested, and what was not

To be filled in from the recorded R11 evidence at the final SHA; until then
nothing below may be claimed:

- Golden journey (two independent installations, one USD 500 pool): not run.
- Fail-closed behaviour table (outage, timeout, malformed, wrong pool,
  unauthorized, stale, unavailable, digest drift): not run.
- No-`enterprise` byte-identical goldens (wire and ledger): not run.
- Connector upgrade and rollback with an unchanged Core binary: not run.
- Admit latency with the sample connector on the release Mac: not measured.
- `corporate-budget` command, enterprise status, JSON, statusline and `doctor`
  output: not built.

Related: [operator guide](corporate-budget/operator-guide.md),
[contract](corporate-budget/contract.md),
[ADR-0027](adr/0027-enterprise-budget-authority.md).
