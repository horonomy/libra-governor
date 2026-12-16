# Local dashboard state fixtures (synthetic)

HORO-2936. Controlled, **synthetic** ledgers so the real `libra-governor dashboard`
(read-only, real HTTP, embedded UI) can be screenshotted in its degraded and edge
states. Every task, amount and outcome is invented. These fixtures exercise how
the dashboard renders ledger rows; they are **not** verification of any real
provider, real usage, or real outcome, and must not be presented as such.

## Generate

The builder is a `#[cfg(test)]` module of the CLI binary crate
(`crates/cli/src/dashboard_state_fixtures.rs`), because the read model is not
reachable from `crates/cli/tests/`. It writes rows only through the ledger's
public write APIs. Outcome attestations use the existing public
`record_outcome_attestation`, as the ledger's own tests do; no production code
gained an authoritative writer.

```bash
LIBRA_FIXTURE_OUT_DIR=/tmp/lgfx-out cargo test -p libra-governor-cli \
  --bin libra-governor dashboard_state_fixtures -- --ignored
```

Pass a **short absolute** directory: each subdirectory is a full
`LIBRA_GOVERNOR_STATE_DIR` and the daemon socket path inside it has a hard
length limit. Then point the dashboard at one set:

```bash
LIBRA_GOVERNOR_STATE_DIR=/tmp/lgfx-out/full libra-governor dashboard
```

A non-ignored test builds the same sets in a temporary directory and checks the
facts below through the dashboard read model, so the fixtures are verified
without a browser.

## Sets

| Set | Contents |
|---|---|
| `full/` | ten tasks covering the states below |
| `stale/` | two closed tasks whose last ledger activity is about 45 days old |
| `empty/` | a current-schema ledger with no task |

Task ids in `full/` are `5e17...` slots (`...0001` to `...000a`).

### `full/` tasks

| Slot | State shown |
|---|---|
| 1 | settled 4000 and P90 10000 tokens known, within budget (overrun `none`), admit, 0 replans (`stable`), outcome attested by `provider` |
| 2 | settled and estimate unknown (no estimate, usage without a token figure), admission `not_evaluated`, overrun `not_evaluable`, unattested |
| 3 | 2 automatic replans (1 loop, 1 count-exceeded) plus 1 manual, `replanned`, outcome attested by `governor_local` |
| 4 | 3 replans at a budget of 3, `escalated_awaiting_approval` |
| 5 | automatic counter 2 but no recorded events: replan `unknown` (never 0) |
| 6 | admission `deny` yet the task ran, over P90, authoritative failure: `avoidable` overrun |
| 7 | admission `approval_required` (resource and time; the decision is not recorded), over P90, only an unverified claim: unattested, `unclassified` overrun |
| 8 | two authoritative rows that disagree: outcome provenance `conflict` |
| 9 | task without a plan: admission `unknown`, open |
| 10 | admitted plan, no receipt: open |

## Honest limits

- The live budget comes from the daemon, not the ledger. With no daemon running
  the budget panel shows `unavailable`; budget freshness is not reported by the
  dashboard at all (`ledger_freshness` is null). `stale/` therefore shows old
  ledger activity, not a stale budget authority answer.
- Timestamps are relative to generation time, so `full/` looks recent and
  `stale/` old; regenerate before a screenshot session.
- No real prompt, path or tool output exists in these ledgers.
