# Enterprise shared budget: executed walkthrough (install, configure, verify, upgrade, rollback, uninstall)

This page is generated from a recorded run, not written by hand. Every command, exit code and output below was
produced by the golden journey (`p11-journey-11.results.json`, sha256 `d798b28362143b1ca8a6db28c9d898bf0cf3234dfc8e78d98b052135648e206e`) against one prebuilt `libra-governor`
binary (sha256 `38c86aa9ddd10da32857a8841d4e8ee114c05d7b7de4824dd0b8400fa0f5bd5e`, unchanged from the first scenario to the last) and a fictional
loopback authority holding one fictional USD 500 pool. `$BIN` is that binary, `$WORK` a scratch directory.
It shows the path an operator takes; it proves nothing about a real budget service (see the not-covered list in the
[operator guide](operator-guide.md)).

## Install, configure, approve and verify (journey S1: PASS)

Scenario title in the journey: Pool and approvals: register, measured approve, test = describe+balance only.

| # | node | command | exit |
|---|---|---|---|
| 1 | 0 | `$BIN corporate-budget register --registration-id journey-reg --connector-id org.journey.connector --connector-version 1.0.0 --executable python3 --arg -I --arg -S --arg $ ...[cut]` | 0 |
| 2 | 0 | `$BIN corporate-budget approve journey-reg` | 3 |
| 3 | 0 | `$BIN corporate-budget approve journey-reg --yes --expect 00000000000000000000000000000000` | 1 |
| 4 | 0 | `$BIN corporate-budget approve journey-reg --yes --expect a499e1c6a44b53d92627955a3486b67f` | 0 |
| 5 | 0 | `$BIN corporate-budget test journey-reg --json` | 0 |
| 6 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 7 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 8 | 0 | `$BIN shared-budget status --json` | 0 |
| 9 | 0 | `SIGKILL daemon process group` | n/a (background) |

Output of command 1:

```
registered journey-reg (unapproved); next: libra-governor corporate-budget approve journey-reg (preview), then approve journey-reg --yes --expect <fingerprint>
```

Output of command 2:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
[stderr] corporate-budget: error: confirmation_required: nothing written; to approve exactly this measurement re-run with --yes --expect a499e1c6a44b53d92627955a3486b67f
```

Output of command 3:

```
[stderr] corporate-budget: error: identity_changed_since_preview: what is being approved differs from the preview; run approve again without --yes
```

Output of command 4:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
```

Checks the journey recorded for this scenario:

- ok: fictional USD 500 pool (50000 cents) is untouched at the authority
- ok: register exits 0 and says unapproved
- ok: approve without --yes previews the measurement and exits 3 (nothing written)
- ok: approve --yes with a wrong --expect fingerprint is refused
- ok: approve --yes --expect <measured fingerprint> approves
- ok: `test` reaches the authority with describe and balance only (no reserve/settle/release/charge)
- ok: an admit under the approved registration is granted
- ok: the authority holds exactly one USD 30 hold for it
- ok: status --json shows the enterprise object with the guarantee label, ready connector, fresh authority balance
- ok: the same binary (sha256) served this scenario as the whole run

## Roll back and re-enable on one unchanged Core binary (journey S8: PASS)

Scenario title in the journey: Upgrade/rollback on the same binary; local path and Codex lane unaffected.

| # | node | command | exit |
|---|---|---|---|
| 1 | 0 | `$BIN corporate-budget register --registration-id journey-reg --connector-id org.journey.connector --connector-version 1.0.0 --executable python3 --arg -I --arg -S --arg $ ...[cut]` | 0 |
| 2 | 0 | `$BIN corporate-budget approve journey-reg` | 3 |
| 3 | 0 | `$BIN corporate-budget approve journey-reg --yes --expect 2e3e81a9cbb28143192e4efda8162b9c` | 0 |
| 4 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 5 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 6 | 0 | `$BIN shared-budget status --json` | 0 |
| 7 | 0 | `$BIN codex-hook user-prompt-submit` | 0 |
| 8 | 0 | `$BIN codex-hook user-prompt-submit` | 0 |
| 9 | 0 | `$BIN daemon stop` | 0 |
| 10 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 11 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 12 | 0 | `$BIN shared-budget status --json` | 0 |
| 13 | 1 | `$BIN daemon run (background)` | n/a (background) |
| 14 | 1 | `$BIN hook user-prompt-submit` | 0 |
| 15 | 1 | `$BIN shared-budget status --json` | 0 |
| 16 | 0 | `$BIN shared-budget status --json` | 0 |
| 17 | 1 | `$BIN shared-budget status --json` | 0 |
| 18 | 0 | `$BIN daemon stop` | 0 |
| 19 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 20 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 21 | 0 | `$BIN shared-budget status --json` | 0 |
| 22 | 0 | `SIGKILL daemon process group` | n/a (background) |
| 23 | 1 | `SIGKILL daemon process group` | n/a (background) |

Output of command 1:

```
registered journey-reg (unapproved); next: libra-governor corporate-budget approve journey-reg (preview), then approve journey-reg --yes --expect <fingerprint>
```

Output of command 2:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
[stderr] corporate-budget: error: confirmation_required: nothing written; to approve exactly this measurement re-run with --yes --expect 2e3e81a9cbb28143192e4efda8162b9c
```

Output of command 3:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
```

Output of command 6:

```
{
  "amounts_usd_cents": {
    "held": 3000,
    "monthly_cap": 50000,
    "overrun": false,
    "remaining": 47000,
    "settled": 0
  },
  "capacity_known": true,
  "clock_anomaly": false,
  "config": {
    "changed_since_start": false,
    "drift": "none",
    "invalid_reason": null,
    "path":
```

This scenario removes the `enterprise` block (rollback: the local path is back, the connector is never contacted) and adds it back
(re-enable), both against the same binary. A change to the connector executable or manifest after approval is not exercised by the
journey; it is the digest-drift path, covered by the tests named in the acceptance matrix rows 4a and 4b (`corporate_budget_cli`,
`enterprise_status`), and requires `corporate-budget approve` again.

Checks the journey recorded for this scenario:

- ok: with the block: admit goes through the authority and status has the enterprise object
- ok: a Codex lane admit never contacts the authority (with and without the codex marker)
- ok: rollback (block removed, same binary): admits locally, ignores the connector, status JSON has no enterprise key
- ok: rolled-back status JSON has exactly the key structure of a never-enterprise local install
- ok: the pristine local install and the rolled-back one never touched the connector
- ok: upgrade again (block re-added, same binary): the authority is back in the path
- ok: the same binary (sha256) served this scenario as the whole run

## Uninstall: remove the `enterprise` block, add it back, rotate the installation id (journey S7: PASS)

Scenario title in the journey: Block removal and re-add; installation id rotation refused then allowed.

| # | node | command | exit |
|---|---|---|---|
| 1 | 0 | `$BIN corporate-budget register --registration-id journey-reg --connector-id org.journey.connector --connector-version 1.0.0 --executable python3 --arg -I --arg -S --arg $ ...[cut]` | 0 |
| 2 | 0 | `$BIN corporate-budget approve journey-reg` | 3 |
| 3 | 0 | `$BIN corporate-budget approve journey-reg --yes --expect 9e2f259008db58f8b4135aa4674b0ea6` | 0 |
| 4 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 5 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 6 | 0 | `$BIN corporate-budget disable journey-reg` | 0 |
| 7 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 8 | 0 | `$BIN corporate-budget enable journey-reg` | 0 |
| 9 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 10 | 0 | `$BIN corporate-budget approve journey-reg` | 3 |
| 11 | 0 | `$BIN corporate-budget approve journey-reg --yes --expect 9e2f259008db58f8b4135aa4674b0ea6` | 0 |
| 12 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 13 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 14 | 0 | `$BIN shared-budget status --json` | 0 |
| 15 | 0 | `$BIN doctor --json` | 1 |
| 16 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 17 | 0 | `$BIN shared-budget status --json` | 0 |
| 18 | 0 | `$BIN daemon stop` | 0 |
| 19 | 0 | `$BIN corporate-budget rotate-installation-id` | 1 |
| 20 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 21 | 0 | `$BIN hook stop` | 0 |
| 22 | 0 | `$BIN hook stop` | 0 |
| 23 | 0 | `$BIN hook stop` | 0 |
| 24 | 0 | `$BIN hook session-end` | 0 |
| 25 | 0 | `$BIN hook session-end` | 0 |
| 26 | 0 | `$BIN daemon stop` | 0 |
| 27 | 0 | `$BIN corporate-budget rotate-installation-id` | 0 |
| 28 | 0 | `$BIN daemon run (background)` | n/a (background) |
| 29 | 0 | `$BIN hook user-prompt-submit` | 0 |
| 30 | 0 | `$BIN shared-budget status --json` | 0 |
| 31 | 0 | `SIGKILL daemon process group` | n/a (background) |

Output of command 1:

```
registered journey-reg (unapproved); next: libra-governor corporate-budget approve journey-reg (preview), then approve journey-reg --yes --expect <fingerprint>
```

Output of command 2:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
[stderr] corporate-budget: error: confirmation_required: nothing written; to approve exactly this measurement re-run with --yes --expect 9e2f259008db58f8b4135aa4674b0ea6
```

Output of command 3:

```
approving registration journey-reg
  connector:     org.journey.connector 1.0.0
  executable:    python3 (canonical: /opt/homebrew/Cellar/python@3.14/3.14.7/Frameworks/Python.framework/Versions/3.14/bin/python3.14; a symlink is involved)
  argv:          ["-I", "-S", "$WORK
```

Output of command 6:

```
disabled journey-reg
```

Checks the journey recorded for this scenario:

- ok: a disabled registration denies config_invalid and never contacts the authority
- ok: enable alone does not restore admission (approval was cleared)
- ok: approving again restores admission
- ok: with the block removed the local path admits, the authority is not contacted, status has no enterprise key
- ok: re-adding the block puts the authority back in the path
- ok: rotation is refused while an enterprise hold is active and the id is unchanged
- ok: after the holds settle, rotation is allowed and the id changes
- ok: everything owed under the old id was mirrored before it rotated (no hold left granted)
- ok: the next reserve is sent under the new installation id
- ok: the same binary (sha256) served this scenario as the whole run

