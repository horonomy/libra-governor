# Libra Governor

> Never start work you are unlikely to afford to finish.

Three coding-agent windows and a handful of subagents are working at once. Each
one sees only its own spend, so you learn the month's total from the invoice.
Libra is a local program that keeps one count for all of them and refuses new
prompts when the budget you set runs low, before the money is spent.

What to look for after setup (`libra-governor shared-budget status`; output
observed from the v0.0.5 release binary, no daemon running):

```
Config: valid; monthly cap $200.00 in America/New_York
Daemon: not reachable ... it was not started. Spend, holds and per-executor figures are unavailable until it runs.
```

With the daemon running, `status` also shows what is held and left.

**v0.0.5 · Apple Silicon macOS · Cooperative Preview, not a hard cap · no build attestation.**
Full limits: [Release status and capability](#release-status-and-capability) below.

How it works: Libra estimates the cost and time of a task *before* letting it
start, tracks spend against that estimate while it runs, and makes any change of
plan a visible decision. See [`PRODUCT.md`](PRODUCT.md) and
[`ARCHITECTURE.md`](ARCHITECTURE.md).

**Product page and hosted docs:** [libra.horonom.com](https://libra.horonom.com) ([docs](https://libra.horonom.com/docs/)) — Developer Preview.

## Requirements

- A Rust toolchain (`cargo`, `rustc`) — see <https://rustup.rs> — only if you
  build from source. The Apple Silicon release tarball needs no toolchain.
- Supported platform for the Cooperative Preview (v0.0.4 and v0.0.5): Apple Silicon
  macOS (aarch64). Linux builds and runs in CI; Intel macOS is not built or
  tested. Both are unsupported and unverified for the local monthly budget;
  Windows is unsupported. Claude Code with hook and statusline support, and/or
  Codex with its hooks support (run `libra-governor install --agent
  codex`) — see `integrations/codex/README.md` for Codex-specific setup
  and capability-tier differences.
- No Docker. No account or login. No SaaS dependency — everything below
  runs entirely on your machine.

## Install

The v0.0.5 GitHub Release carries an Apple Silicon macOS tarball
(`libra-governor-aarch64-apple-darwin.tar.gz`) with a sha256 but **no**
build-provenance attestation; see `docs/release-notes/v0.0.5.md`. The v0.0.4
release does carry an attestation (`gh attestation verify <file> --repo
horonomy/libra-governor`; `docs/release-notes/v0.0.4.md`). No other platform
is published. There is no
`curl | sh`-a-prebuilt-binary path to offer honestly. Either install the
tarball (next section) or build from source, using a clone with
`cargo install`:

```bash
git clone https://github.com/horonomy/libra-governor.git
cd libra-governor
./scripts/install.sh
```

`scripts/install.sh` runs `cargo install --path crates/cli --locked`,
wires this binary's hooks and statusline into
`~/.claude/settings.json` (via `libra-governor install` — see
"Uninstall" below for exactly what that touches), and finishes by
running `libra-governor doctor` so you see real, current state rather
than an installer's own claim of success. If you want the six hooks
without changing Claude Code's statusline setting, use
`./scripts/install.sh --hooks-only` or, after installing the binary,
`libra-governor install --hooks-only`. This mode preserves `statusLine`
exactly as found, including leaving it absent; default install behavior is
unchanged.

Equivalent manual steps, if you would rather not run the script:

```bash
cargo install --path crates/cli --locked
libra-governor install
libra-governor doctor
```

### Install the v0.0.5 tarball (Apple Silicon macOS only)

```bash
mkdir libra-v0.0.5 && cd libra-v0.0.5
gh release download v0.0.5 --repo horonomy/libra-governor
shasum -a 256 -c libra-governor-aarch64-apple-darwin.tar.gz.sha256
tar -xzf libra-governor-aarch64-apple-darwin.tar.gz
mkdir -p ~/.local/bin
cp libra-governor-aarch64-apple-darwin/libra-governor ~/.local/bin/
~/.local/bin/libra-governor --version      # libra-governor 0.0.5
~/.local/bin/libra-governor install
~/.local/bin/libra-governor doctor
```

- The binary is ad-hoc signed and **not notarized**. Download it with `gh` (as
  above) or `curl`. A copy saved by a web browser carries macOS's quarantine
  attribute, and Gatekeeper may refuse to run the extracted binary (not tested
  here); if it does, remove the attribute only after you have verified the
  checksum (`xattr -d com.apple.quarantine <file>`). v0.0.5 has no attestation to
  check; the sha256 file only shows the download matches what was published. To
  verify an attestation, install v0.0.4 instead (same steps with `v0.0.4`, plus
  `gh attestation verify libra-governor-aarch64-apple-darwin.tar.gz --repo horonomy/libra-governor`).
- `install` writes the binary's absolute path into the hook commands in
  `~/.claude/settings.json`. Keep the binary at one stable path: installing
  again from a different path can leave a second hook set (see the v0.0.4 release
  notes), and a path containing whitespace or a shell metacharacter is refused.
  Put `~/.local/bin` on your `PATH` yourself if you want to type
  `libra-governor` without the path.
- **Upgrade** (from an earlier build, including from a source-built v0.0.1 or
  v0.0.2): run `libra-governor daemon stop` first so the old daemon does not keep
  serving, then replace the binary at the path it already runs from (a source
  build lives in `~/.cargo/bin`; the `cp` target above is for a fresh install, and
  a different path leaves a second hook set). The ledger is migrated by the new
  daemon on the next prompt; the producer's post-publication QA checked this with
  synthetic ledgers built from the v0.0.1 and v0.0.2 migration files (not a real
  user ledger, and not yet independently re-run). There is no downgrade path: a v0.0.4 ledger is at schema v24 and
  has not been tested against older binaries (`doctor` flags a ledger that is
  ahead of the binary).
- **Uninstall / rollback**: see "Uninstall" below; the tarball binary is deleted
  by hand. To roll back, uninstall, delete the binary, and keep the
  `settings.json.libra-backup-*` file if you need your original
  `settings.json` byte for byte.

## Quickstart (5 minutes)

1. Run the install steps above.
2. Restart Claude Code (or start a new session) so it picks up the
   `settings.json` change.
3. Open any project in Claude Code and submit a prompt.
4. Watch the statusline (bottom of the Claude Code UI) update within a
   couple of seconds to something like this (this is the per-task estimate; the
   shared-budget count from the opening is `libra-governor shared-budget status`):

   ```
   libra: task a1b2c3d4 | plan e5f6a7b8 | preflight: Preflight complete | recon: 0.0s | remaining P90: 42s | stable
   ```

5. Run `libra-governor doctor` any time to check on things.

That's it — the `balanced` policy preset and no enforcement gateway are
the defaults, and with no `shared-budget.json` nothing here blocks or
interrupts your normal Claude Code workflow (see "Safe defaults" below). If
you turn on the optional local monthly budget, a prompt can be refused (see
"Local monthly budget").

## Release status and capability

**Release status.** The latest *published* release is **v0.0.5** (tag `v0.0.5`, GitHub pre-release, 2026-11-23; Apple Silicon macOS only). It carries the **local monthly shared budget** Cooperative Preview introduced in v0.0.4 ([ADR-0026](docs/adr/0026-local-monthly-shared-budget.md), [ADR-0025](docs/adr/0025-v0-0-4-scope-evidence-and-exclusions.md)), adds **opt-in, off-by-default Codex accounting** against the same shared budget, plus an enterprise path for a pool owned by your own budget service that has only been exercised against a fake authority, not a real company service (see "Local monthly budget" below). It is a Cooperative Preview, not a hard cap. Its verification is stated in [`docs/release-notes/v0.0.5.md`](docs/release-notes/v0.0.5.md): local only, hosted CI not run, real-provider rechecks not run on the final build, and no build-provenance attestation. `main` may carry documentation changes newer than the tag. v0.0.3 is a separate line (`release/v0.0.3`, [ADR-0014](docs/adr/0014-v0-0-3-go-scope-and-exclusions.md)). The feature set below is the v0.0.3 baseline that `main` builds on: everything from v0.0.2 (the v0.0.1 MVP 3
local flow, Codex support, local extension points — see below) plus the
Agent Execution Economics work (HORO-1666–1673, HORO-1689): hierarchical
resource accounting, a progressive remaining-cost estimator with shadow
runtime decisions, counterfactual policy replay, and economic-truth
reconstruction (`libra-governor economics explain`).

### Capability status (v0.0.3 baseline; v0.0.4 evidence lives in ADR-0025) — what is production-evidenced and what is not

These labels were set at v0.0.3 for the estimator and accounting features listed
here. The shared monthly budget that v0.0.4 and v0.0.5 added is not in this
list; its limits are under "Local monthly budget".

The founder's v0.0.3 GO verdict is **narrowed to the evidence that actually
exists.** Full record: [`docs/adr/0014-v0-0-3-go-scope-and-exclusions.md`](docs/adr/0014-v0-0-3-go-scope-and-exclusions.md).

**Production-evidenced** (real DogFood evidence, not just synthetic tests —
see `experiments/v003_1689_dogfood/README.md`):
- Duration estimation (the progressive/bucketed estimator, `libra-governor
  calibration report`).
- Admission (preflight cost/time estimation and admission-replay policies).
- Flat / single-tenant resource accounts — the only account shape any real
  installation has ever produced.

**Implemented and tested, but explicitly not yet production-evidenced — do
not rely on these for production decisions:**
- The shadow-decision / early-warning mechanism (proactive Stop/Degrade
  proposals). Real-usage measurement has twice (synthetic and real
  DogFood) produced zero classifiable samples against the pre-registered
  floors. Tracked: HORO-1693.
- Multi-level / multi-tenant hierarchical custody accounting
  (organization → principal → session → agent). No real installation has
  ever created a non-flat account; the code path has no production caller.
  Intentionally kept research/latent — see HORO-1694. Not wired further
  without a real multi-level product requirement.

### Also in this release (carried from v0.0.2)

- **Codex support** (HORO-1157/1167) — Claude Code and Codex share the
  same Governor core through a stable Agent Adapter contract; capability
  differences between the two are reported honestly, not papered over.
- **Local extension points** (HORO-1174) — an optional, outbound-only
  Business Context Provider fetch and signed event/policy webhooks, plus
  one inbound path over the existing 0600 Unix socket for external
  Outcome Providers. Off by default; narrowing-only where it touches
  policy (see `docs/adr/0005-local-extension-points.md`).

**Team Alpha (a hosted control plane for shared team policy) is not part
of this release.** It remains gated on real evidence that the local
product sees repeated use — see HORO-1154.

## Local monthly budget (optional, Cooperative Preview)

Libra keeps one count for every Claude Code session and subagent on this machine
(see the opening of this README). Before each prompt it reserves a hold from the
shared remainder; when less than one hold is left, sessions that hold no budget
are blocked. You do not need it if you run one agent at a time.

It is a cooperative limit on Libra's own estimates, not a hard cap and not your
provider bill. Observed with the v0.0.5 pre-release binary (2026-11-24, sha256
verified, isolated state dir, no daemon running):

```
$ libra-governor shared-budget init --monthly-usd 200 --time-zone America/New_York
  Monthly cap:  $200.00 (calendar month in America/New_York)
  Turn hold:    $10.00 reserved per prompt
  Guarantee:    admission-bounded (cooperative); Libra-accounted list-price-equivalent USD, not a provider bill or quota
$ libra-governor shared-budget status
Config: valid; monthly cap $200.00 in America/New_York
Daemon: not reachable ... it was not started. Spend, holds and per-executor figures are unavailable until it runs.
```

With the daemon running, `status` also lists settled, held and remaining USD per
executor (per its `--help`; not run here), and `doctor` checks the same state.
The limits below say what the count does and does not cover.

You can cap what Claude Code may spend in a calendar month on this machine
(and, from v0.0.5, optionally Codex too; see below). It is off
until you create the file:

```bash
libra-governor shared-budget init --monthly-usd 200 --time-zone America/New_York
libra-governor shared-budget status
```

`--time-zone` is required, an IANA name: the month starts and ends in that
zone and there is deliberately no UTC default. `--turn-hold-usd` (default
`10`) is what each prompt reserves up front; it must fit inside the cap.
Run `libra-governor install` first so the hooks are wired.

For a company-wide pool owned by your own budget service instead of a local cap,
see the enterprise operator guide ([`docs/corporate-budget/operator-guide.md`](docs/corporate-budget/operator-guide.md));
it describes the implemented commands; verification status is in
[`docs/acceptance/ACCEPTANCE-ENTERPRISE.md`](docs/acceptance/ACCEPTANCE-ENTERPRISE.md).

**What it is.** An admission-bounded (cooperative) limit on Libra-accounted,
list-price-equivalent USD, shared by every Claude Code session and subagent
(and, in v0.0.5 only and if you opted in, Codex main-lane turns;
no Codex subagents; v0.0.4 never counts Codex)
on this host and OS user. When less than one turn hold remains, a prompt from
a session that holds no budget is blocked with a message that names the
period end in your zone and how to raise the cap.

**What it is not.** Not a provider bill, not provider quota and not a hard
spending cap. With hooks only, spend *inside* a turn is seen after the fact,
so a turn can cost more than its hold. Codex sessions are never counted in
v0.0.4, and are counted in v0.0.5 only if you opt in (see
"Codex accounting" below).
There is no gateway hard cap. Evidence is `TestOwnedLive` (real binaries and
a real Claude Code build driven against a fake loopback upstream with synthetic
usage), not observed against real provider traffic, billing or latency.

**Cooperative Preview: what to expect.** v0.0.4 shipped this, and v0.0.5 keeps it, as a preview of
cooperative admission, by founder scope decision (ADR-0026). It is not the
original strict hard-cap guarantee.

- *Not a strict monetary cap.* A prompt is admitted or refused up front;
  nothing stops spend once a turn is running, so in-turn overshoot is possible.
- *Codex is not counted (v0.0.4) unless you opt in (v0.0.5 only).* There is no gateway hard cap for the monthly
  budget. In v0.0.5, S11b to S11f are merged as dark code behind
  `enforcement=gateway`, which is off by default and is neither enabled nor
  supported for use; no hard-cap guarantee is claimed, and enabling it awaits a
  founder decision. Otherwise the optional local gateway is a separate,
  per-task mechanism that is not connected to the monthly budget. Codex accounting (v0.0.5) is
  opt-in and off by default; see "Codex accounting" below.
- *Not your bill.* Amounts are Libra's list-price-equivalent estimates, or the
  flat turn hold when a turn cannot be measured. The pinned table can drift
  from the provider bill in either direction (prices change); see ADR-0026.
- *Accounting boundary.* Counted: Claude Code sessions and subagents whose
  settlement hooks run and whose transcripts can be read and attributed, plus
  (v0.0.5 only) Codex main-lane turns if you opted in. Not counted or not attributable:
  any other executor, Codex subagents, a subagent without a
  readable transcript or agent id, and spend outside Claude Code. Such spend
  can settle at the flat hold, be recorded unattributed, or be missed. See
  `docs/execution-owner-contract.md`.
- *Known unmeasured or early-opening cases.* Turns around `/compact`, a
  partly flushed interactive turn that settles before its last record is
  written, a subagent file over 32 MiB, and a hook that fails open while the
  daemon is down can be under-counted or missed. A forward clock jump or a
  time-zone change near a month edge opens the next month's budget early.
  `shared-budget init --force` regenerates the file: flags you pass win, and
  every other setting of the existing file (`pricing_overrides`, the subagent
  fallback, turn hold, soft limits, enforcement) is carried over. A key this
  version does not know is reported and left only in the backup. A value
  that no longer validates is reported and replaced by its default. The
  previous file is kept as `shared-budget.json.bak-<UTC timestamp>` (earlier
  backups are never overwritten), and stdout names it. In the published v0.0.4
  `--force` replaced the whole file and kept no backup.
- *Published v0.0.4: every subagent can be booked at the flat turn hold
  (known High defect, HORO-2446).* On real Claude Code 2.1.306 the
  `SubagentStop` hook ran before the host had written the subagent's final
  transcript record, so Libra booked the flat hold (default $10) for each
  subagent instead of its measured cost (about a cent in the test). That booking
  is never refunded. This was measured against a local fake API with
  instantaneous responses; how often it happens with real provider timing is
  untested. It affects Libra's own monthly ledger and its refusals, not your
  provider bill: with a $25 cap, after two subagent runs ($20 settled, $4.97
  remaining) further prompts were refused ("shared monthly budget exhausted").
  From the $10 hold, about four subagent runs leave a $50 cap unable to admit
  another prompt (an estimate; up to three were measured). Repeated and
  parallel subagents each added one flat hold; no hold was left stranded.
  A tested interim workaround: remove the `SubagentStop` entry that
  `libra-governor install` added to the `hooks` section of Claude Code's
  `settings.json`, leaving the other hooks in place. The subagents were then
  settled from their transcripts at the parent turn's `Stop` (cents, per-agent
  rows kept). Limits: it was tested with `claude -p` and subagents that finished
  before the parent turn ended, the `Stop` sweep is capped per turn so heavy
  subagent use can settle later, running `libra-governor install` again
  restores the hook, and it is not a fix. A hand-written
  `subagent_unmeasured_charge_usd_cents` in `shared-budget.json` lowers the flat
  charge but under-counts a subagent that is genuinely unmeasurable. Do not
  raise the cap or turn the budget off to work around this. A fix is merged
  in the v0.0.5 source (before the `v0.0.5` tag), but subagents on a real host
  were not verified for v0.0.5 (release notes), so treat it as unconfirmed.

**Codex accounting (v0.0.5; opt-in, off by default).** Codex is not
admitted or charged unless **both** a configured `shared-budget.json` **and**
the marker file `<state-dir>/shared-budget.codex` exist; delete the marker to
switch it off again (it is checked on every call). Without the marker the
shared budget is untouched: the Codex hooks send no shared-budget admission or
settlement, the daemon answers shared-budget Codex requests `not_configured`
and the shared-budget tables do not change. The task preflight and receipt
behaviour that existed in v0.0.4 is not changed by v0.0.5 and still runs: the
prompt hook prints the preflight `additionalContext`, `Stop` prints an
Estimate-vs-Actual receipt to stderr, and the task ledger tables (tasks, plans,
contracts, reservations, receipts and related rows) gain rows. To enrol, create
the marker as a plain empty regular file (a symlink does not count) next to
`shared-budget.json`: find the state directory from the path
`libra-governor shared-budget status` prints for `shared-budget.json`
(`status --json` also prints `state_dir`; with no budget file `status` prints
`No shared-budget.json in <dir>`). The directory is
`$LIBRA_GOVERNOR_STATE_DIR` (used as is, takes precedence) or
`$XDG_STATE_HOME/libra-governor`, else `~/.local/state/libra-governor`. Then
`touch <state-dir>/shared-budget.codex`. There is no CLI subcommand for this.
When enrolled:

- Codex hooks run only after you trust them in Codex's `/hooks`. Untrusted
  hooks are skipped silently and leave an enrolled install ungated; `doctor`
  can report trust as "likely not yet trusted" or "unknown", never "trusted".
- (v0.0.5, not in the published v0.0.4 binary, where Codex turns are
  not counted at all.) Codex turns are priced from the pinned OpenAI
  list prices (standard tier, short context; `pricing-2026-11-static-v5`) for gpt-6.1-sol, gpt-6.1-terra, gpt-6-sol, gpt-6-astra, gpt-6-luna and gpt-5.3-codex; a
  `pricing_overrides` entry takes precedence. `gpt-6.1-sol` cache writes are priced at 1.25x input ($2.50 per 1M) because the provider invoices them that way; the other listed OpenAI rows price a cache write as input, so a Codex turn on them is under-counted if OpenAI bills them a write premium too. Any other Codex model (for
  example `gpt-5.6-*`, whose list price is promotional until 2026-11-30, or a
  variant id such as `gpt-6.1-sol-pro`) is unpriced: its turns book the flat
  hold, unmeasured, and are never trued up. OpenAI bills prompts above 272K
  input tokens at a higher rate that the table cannot express, so such turns
  are under-counted.
- A turn Codex interrupts or aborts writes no usage record, so that spend is
  under-counted. A turn longer than the one-hour hold is settled late on
  partial usage.
- Codex subagents are neither admitted nor settled.
- The marker must be a regular file; a symlinked marker does not count.
- There is no Codex `PreToolUse` gate and no mid-turn hold renewal.
- A flat hold is never refunded by a later true-up.
- The marker together with `LIBRA_GOVERNOR_CODEX_EXECUTION_OWNER=1` blocks the
  prompt with an explicit reason; unset one of them.
- Run the daemon and the CLI from the same release; a daemon built before the
  Codex hooks leaves an enrolled install ungated until it is restarted.
- Support was derived from reading Codex source at 0.160, 0.163, 0.164 and
  0.165 and from synthetic fixtures. It was then run against one real Codex
  host (codex-cli 0.163.0, a few trivial turns in an isolated QA home):
  trusted hooks fire, a turn is admitted and settled from measured rollout
  usage, the block decision is honoured, untrusted hooks are skipped silently,
  and a resumed session is booked once per turn. Interrupt, compact and fork
  behavior, other Codex versions and provider billing were not run. Setup:
  `integrations/codex/README.md`.

**Where to look.** `libra-governor shared-budget status` (add `--json`),
the `shared_budget_*` checks in `libra-governor doctor`, and a `budget $x/$y`
segment on the statusline that adds `budget low: new sessions blocked` when less
than one turn hold remains.

**Change or remove it.** Edit `shared-budget.json` in the state directory
(`status` prints its path) or delete it; the daemon re-reads it on every
decision, so the change applies from the next prompt. To regenerate it from flags
(keeping your other settings) use `shared-budget init --force`.

Details: [ADR-0026](docs/adr/0026-local-monthly-shared-budget.md) and
[`integrations/claude-code/README.md`](integrations/claude-code/README.md).

## Your first preflight, walked through

When you submit a prompt, the `UserPromptSubmit` hook
(`libra-governor hook user-prompt-submit`) sends it to the local daemon,
which:

1. Starts itself on demand if it is not already running (no separate
   "start the daemon" step — see
   [`integrations/claude-code/README.md`](integrations/claude-code/README.md#daemon-lifecycle)).
2. Runs bounded, read-only reconnaissance against your repository (file
   counts, detected build/test tooling — never raw file contents).
3. Drafts a Completion Contract and a probabilistic P50/P80/P90
   cost/time estimate from your own local history (or an honestly
   labeled cold-start estimate on a fresh install — see
   [`crates/domain/src/estimate.rs`](crates/domain/src/estimate.rs)).
4. Evaluates admission against your active policy preset and reserves
   the Completion Reserve required to *finish* the task, not just start
   it.
5. Surfaces the result into Claude's own context (the preflight summary)
   and the statusline.

As you work, `PostToolUse` cheaply counts tool calls, and if the run
materially deviates from what the plan implied (a possible tool-call
loop, or a call count history says is atypical), the daemon
automatically replans — recomputing and widening the remaining estimate,
subject to a cooldown/max-replan budget — and the statusline shows this
(`replanned x2`, or `escalated at the replan budget` once that budget is exhausted).
See
[`crates/domain/src/replan.rs`](crates/domain/src/replan.rs) for exactly
what signals this is (and honestly is not) able to detect from Claude
Code's hook payloads. On `Stop`, the session's task is finalized into an
`ExecutionReceipt` — the estimate-vs-actual record used for calibration
(`libra-governor calibration report`).

## Policy presets

Four named presets, defined in
[`crates/domain/src/policy.rs`](crates/domain/src/policy.rs):
`balanced` (the default), `deadline_first`, `cost_first`, and
`strict_budget`. Select one (and optionally scale its resource/time
target) via an optional `config.json` in the daemon's state directory —
full field reference in
[`integrations/claude-code/README.md`](integrations/claude-code/README.md#configuring-the-daemon-configjson).
Absence of `config.json` is the normal case; every existing install
without one keeps the `balanced` default unchanged. `libra-governor
doctor` reports which preset is actually active.

## Statusline and replanning

The statusline is the visible explanation channel for what the daemon
has decided — not something buried in a log file you never open. It
shows the current task id, plan id, preflight/recon status, the current
remaining P90 estimate, and replan state (`stable`, `replanned xN`, or
`escalated at the replan budget`).

Claude Code gives a scope exactly one `statusLine.command`, so Libra does
not take it. The supported surface is a provider document composed by a
shared host alongside your own statusline and any other Horonom product's:

```bash
libra-governor statusline provider   # one versioned JSON document, read-only, always exit 0
libra-governor statusline explain    # the long form the statusline has no room for
```

[`docs/statusline.md`](docs/statusline.md) covers opting in, what the
provider never emits, and migrating off an external wrapper. Bare
`libra-governor statusline` still prints today's one-line render
unchanged — see
[`crates/cli/src/statusline.rs`](crates/cli/src/statusline.rs) for that
logic and [`crates/cli/src/statusline_provider.rs`](crates/cli/src/statusline_provider.rs)
for the provider's; both are unit-tested independently of a live socket.

## Diagnostics: `libra-governor doctor`

A read-only diagnostic snapshot — never spawns the daemon, never mutates
anything, never prints a secret value (only presence/absence — see
"Security & privacy" below):

```bash
libra-governor doctor          # human-readable
libra-governor doctor --json   # machine-readable: {"findings": [...], "daemon": {...} | null}
```

It reports, combining local file checks with a `Request::Doctor` round
trip to the daemon when one is reachable:

- Daemon availability and version, and whether its protocol version
  matches this CLI's own (a version-skewed daemon is reported as an
  error naming the fix — restart it).
- SQLite ledger schema version vs. this build's latest known migration.
- Claude Code hook/statusline wiring (`~/.claude/settings.json`).
- The active admission policy preset.
- Gateway configuration presence, whether it is actually running, and
  its honest capability tier (see "Enforcement gateway" in
  [`integrations/claude-code/README.md`](integrations/claude-code/README.md#enforcement-gateway-horo-1144--optional-off-by-default)).
- `config.json` presence and validity, checked both locally (so a fresh
  install with no daemon running yet still catches a corrupt file) and,
  when a daemon is reachable, against what it actually loaded at
  startup — a present-but-invalid file is flagged as an error either way
  (the daemon is silently running on its hardcoded defaults until this
  is fixed).
- Stale config: whether a currently-running daemon's in-memory policy
  preset/gateway presence still matches what's on disk right now — an
  edited `config.json` with no daemon restart since is flagged as an
  error naming the fix (restart it).
- Telemetry posture (see "Security & privacy" below).

Exit code `0` unless at least one finding is error-severity — a daemon
that simply has not started yet (the normal state before your first
prompt) is a warning, not a failure.

## Evidence export (opt-in, manual): `libra-governor evidence-report`

This is **not telemetry**. Nothing here runs automatically, nothing runs
in the background, and this command itself makes zero network calls
— it is a manual self-report export you run deliberately and send (or
not) yourself. (The separate, opt-in metadata sync is described under
"Security & privacy" below.)

It exists for HORO-1154: when a real Claude Code/Codex power user is
participating in an evaluation and has agreed to share their local usage
signals with the founder, this gives them a way to do that without
handing over prompt text, source code, or tool output.

```bash
libra-governor evidence-report consent   # records explicit opt-in, once
libra-governor evidence-report           # refuses without the above
```

`consent` writes a timestamped marker to
`~/.local/state/libra-governor/evidence_consent.json`. Without it,
`evidence-report` refuses outright and explains why — it never collects
or writes anything on your behalf without this explicit step.

With consent on record, `evidence-report`:

1. Reads coarse, privacy-safe **counts** out of your local ledger: how
   many preflights you've run, how many were admitted vs. denied, how
   many replans happened, how many tasks you finished (Execution
   Receipts). Every one of these is a `COUNT()`-style aggregate — see
   `libra_governor_ledger::EvidenceAggregates`, which is structurally
   incapable of holding a prompt fragment, a file path, or tool output.
2. Reads whether Claude Code's hooks/statusline are currently wired into
   `~/.claude/settings.json` — a real, observable fact. It explicitly
   **cannot** detect whether you ran a session with the hooks removed or
   otherwise worked around them; that is invisible from inside this
   product, and the exported report says so in plain language rather
   than inventing a signal for it.
3. Prompts you, interactively, for the open-ended questions HORO-1154
   asks about: perceived friction, whether you'd route more work through
   it, team/Codex demand, and a willingness-to-pay signal. Whatever you
   type is included verbatim — this is genuinely your own words, never
   inferred or fabricated on your behalf.
4. Writes one JSON file and one Markdown file locally, under
   `~/.local/state/libra-governor/evidence-reports/`, and prints their
   paths. That's it. **You** decide whether and how to send either file
   to anyone (e.g. attach the Markdown to an email) — this command never
   does that for you.

See `crates/cli/src/evidence_report_cmd.rs` for the full contract and
`crates/cli/tests/evidence_report_privacy.rs` for the automated evidence
that a real prompt nonce, driven through a real Preflight, never appears
anywhere in the exported files.

## Troubleshooting

Real, observed failure modes and the exact fix — not invented generic
advice:

| Symptom | Cause | Fix |
|---|---|---|
| `doctor` reports a protocol version mismatch | You upgraded the binary while an old daemon was still running (every `PROTOCOL_VERSION` bump has required this — see [`crates/protocol/src/lib.rs`](crates/protocol/src/lib.rs)'s bump history) | `libra-governor daemon stop`; the next hook invocation respawns it |
| Statusline shows `libra: -` | The daemon is not running; `statusline` never spawns one by design (a refreshing statusline spawning a daemon would be a race factory) | Submit a prompt — `hook user-prompt-submit` spawns it on demand |
| `doctor` reports `config.json ... rejected` | A typo or invalid value in `config.json` — full detail is in `daemon.log`, not swallowed | Fix the file (see the field reference in `integrations/claude-code/README.md`); the daemon keeps running on defaults meanwhile, never crashes on this |
| `doctor` reports `stale_config` | You edited `config.json` after the daemon last started, so it's still running on the old values | `libra-governor daemon stop`; the next hook invocation respawns it with the new file |
| `doctor` reports `stale_runtime` | You replaced the installed binary while an old daemon was still running — the daemon's own executable (hashed at startup) no longer matches what is on disk at the installed path | `libra-governor daemon stop`; the next hook invocation respawns it running the new binary |
| `doctor` reports `orphan_socket` | `daemon.sock` exists but `daemon.pid` is missing or unreadable — either a stale leftover from an unclean exit, or a live daemon old enough to predate the pid-record feature | Confirm via `ps`/`lsof` whether a Governor daemon still holds the state dir; if not, remove `daemon.sock` and `daemon.log` by hand (`doctor` never deletes these itself) |
| `install` says an existing `statusLine` was left untouched | You already had a non-Governor `statusLine` configured in `~/.claude/settings.json` | You do not have to choose. Register `statusline provider` with the shared statusline host and both render — see [`docs/statusline.md`](docs/statusline.md). `install` never overwrites a foreign `statusLine` |
| `doctor` reports the ledger schema is ahead of this binary | A newer daemon build already migrated the database, and you are now running an older CLI/daemon binary | Rebuild/reinstall this binary at the newer version |
| Gateway configured but `doctor` says `not running` | Configuration validation or credential resolution failed at daemon startup (fails open, never takes the daemon down) | Run `libra-governor gateway status` for the exact `disabled_reason`; the daemon keeps serving hooks/statusline normally either way |
| A gateway request is refused with HTTP 403 | The gateway's own admission failed closed (see `x-libra-decision` header) | See "What a refusal looks like" in `integrations/claude-code/README.md` |

## Security & privacy

Truthful, matching the actual implementation — not aspirational copy:

- **What stays local:** full prompt text, source code, and raw tool
  output never leave your machine as part of Libra's own operation —
  this is a structural guarantee, not a policy switch (see
  [`ARCHITECTURE.md`](ARCHITECTURE.md#privacy-boundary)). The ledger's
  schema has no column for a raw prompt, file content, or tool output —
  see `crates/ledger/migrations/0001_init.sql` and
  `libra_governor_domain`'s crate-level docs.
- **What is persisted in SQLite** (`~/.local/state/libra-governor/ledger.sqlite3`,
  owner-only `0700`/`0600` permissions): task/plan/contract structure,
  estimates, execution receipts (tool-call counts, duration, outcome),
  reservation/settlement ledger entries, and — only when the optional
  gateway is enabled — a `gateway_requests` provenance row per proxied
  request that has **no column for a body, a header, a prompt, or tool
  output** (see `crates/ledger/migrations/0007_gateway_requests.sql`).
- **What may pass through the optional gateway:** only traffic you
  explicitly route through it (`ANTHROPIC_BASE_URL` pointed at the
  gateway's loopback address). It is off by default
  (`DaemonConfig.gateway: None`). Even when enabled, it enforces
  provider-spend limits — it does not inspect, log, or exfiltrate
  request/response bodies at any level; there is deliberately no debug
  body-dump switch anywhere in the code.
- **What is uploaded, and when:** nothing by default. There is no hidden or
  default-on telemetry in this repository: no usage reporting, no update check
  and no background upload. The one upload path is the **opt-in metadata
  sync**, which is explicit and operator-approved: it is off until you run
  `libra-governor sync enroll`, read `sync preview --json`, and then run
  `sync approve --expect <digest>` with the digest that preview printed. After
  that, and only while the daemon runs, it sends the closed, versioned
  task-metadata record described in `schemas/sync/0.2` (never prompts, source,
  tool output, secrets, file paths, repository, branch, hostname or OS user),
  only for tasks closed after you approve, to the endpoint you enrolled. If you
  never enrol, nothing is queued or sent; `libra-governor doctor`'s telemetry
  finding reports the absence of any default-on telemetry path, not the
  absence of the opt-in sync. The one other export is `libra-governor
  evidence-report` (see "Evidence export" above): a manual command that writes
  a local file and makes no network call of its own.
- **Pause, resume, disable, revocation and remote data are different things:**
  `sync pause` stops delivery and keeps the enrolment, approval and queued
  records; `sync resume` restarts delivery; `sync disable --yes` clears the
  local sync state (enrolment, approval, queue, dead letters and the stored
  credential). None of them revokes the credential on the control plane or
  deletes data that was already synchronized: those are control-plane actions
  (revoke the installation, delete the data there). A synchronized record
  cannot be recalled by the local tool.
- **Self-hosted control plane behind a private CA:** `sync enroll` takes an
  optional `--ca-file <pem>`. The file must contain certificates only (a
  private key is refused); it is validated once, stored in
  `<state dir>/sync/ca.pem` (mode 0600), and trusted in addition to the built-in
  public roots for that one enrolled endpoint. Be clear about what you are
  doing: you are choosing who may impersonate your control plane, and the
  sync credential is sent to whoever holds a certificate that chain-builds to
  that CA for the endpoint's name. Give only the CA of a server you run.
  Certificate name checks stay on and the address deny-list is unchanged (a
  private address still needs `--allow-private-network`). `sync status` shows
  the SHA-256 fingerprint of each certificate. To change the CA, run
  `sync disable --yes` and enrol again; `disable` removes it with the
  credential.
- **Egress inventory:** [`docs/egress-inventory.md`](docs/egress-inventory.md)
  lists every outbound pathway in this repository. In short: only
  `crates/gateway` (opt-in, allowlisted upstream, default
  `api.anthropic.com`), `crates/extension` (loopback-literal webhooks) and
  `crates/sync-client` (the opt-in metadata sync; off by default, HTTPS only,
  resolved addresses checked against a deny-list) hold network clients, and a test in `cargo test` fails if any other crate
  gains a network dependency or socket/client code. Evidence export refuses
  every transport except local-only for every profile; the corporate/personal
  profile is a data stamp, not a network switch. There is no telemetry or update
  check, and no upload unless you enrol the opt-in metadata sync. Not enforced by Libra: Claude Code's own telemetry and
  WebFetch (including `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`) are host
  traffic that Libra does not control; `doctor` only reports whether
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` is set (a non-empty process value or a `settings.json` key; the value is
  never printed or interpreted).
- **Logs and receipts:** `daemon.log`
  (`crates/daemon/src/log.rs`) never receives raw prompt text or hook
  payload content. Execution receipts record structural facts (counts,
  durations, outcome) never the content that produced them.
- **API/BYOK vs. subscription enforcement — exact limits:** reusing
  HORO-1144's model rather than re-describing it inconsistently — see
  `EnforcementCapabilities`/`EnforcementTier` in
  [`crates/domain/src/capability.rs`](crates/domain/src/capability.rs)
  and the capability-tier table in
  [`integrations/claude-code/README.md`](integrations/claude-code/README.md#capability-tiers--what-each-mode-can-honestly-claim).
  In short: a Governor-held API/BYOK credential gets a genuine pre-spend
  monetary hard cap; a forwarded subscription credential gets exact
  token observation but **no** monetary cap (the provider does not
  expose that quota's accounting to us); no gateway gets neither — hooks
  are advisory only. `libra-governor gateway status` and
  `libra-governor doctor` report which one your deployment actually is.
- **How to disable/remove the integration:** see "Uninstall" below.

## Safe defaults

Advisory behavior never unexpectedly blocks an existing Claude Code
workflow: with no `shared-budget.json`, every hook is advisory-only (no
`{"decision": "block", ...}` is emitted). The one exception is the optional
local monthly budget: once you create `shared-budget.json`, `UserPromptSubmit`
refuses a prompt when the pool is exhausted, the budget file is invalid, a clock
anomaly is flagged, or the daemon cannot be reached. `PreToolUse` denies a tool
call only on those explicit budget decisions (exhausted, invalid, clock
anomaly); with the daemon down it allows the call. No other hook blocks — see
[`integrations/claude-code/README.md`](integrations/claude-code/README.md#what-this-integration-intentionally-does-not-do-yet),
and hard enforcement requires you to deliberately configure and start
the optional gateway with a compatible credential/provider
configuration — configuration validation *refuses to start* a
combination that would overclaim a monetary cap it cannot honor (see
`libra_governor_gateway::config::validate`). Conflicting or invalid
configuration is diagnosed (`libra-governor doctor`, `daemon.log`)
rather than silently overwritten. `libra-governor install` merges into
`~/.claude/settings.json` — it never replaces the file wholesale; see
`crates/cli/src/claude_settings.rs` for the exact safe read-modify-write
algorithm.

## Uninstall

```bash
libra-governor uninstall          # removes settings.json keys only; asks before deleting state
libra-governor uninstall --yes    # also deletes the state directory without prompting
```

Removes exactly what this integration's own installer added:

1. The `UserPromptSubmit`/`PostToolUse`/`Stop` and `PreToolUse`/`SubagentStop`/`SessionEnd`
   hook entries,
   `statusLine`, and — if present — the gateway's `env.ANTHROPIC_BASE_URL`
   (loopback-only) and `apiKeyHelper` keys from `~/.claude/settings.json`.
   Every other key in that file — anything from another tool, or your
   own hand edits — is preserved with its original value untouched (see
   the ownership predicate in `crates/cli/src/claude_settings.rs`, and
   its test suite that seeds foreign content and asserts every foreign
   value survives). The file itself is rewritten as pretty-printed JSON
   with keys in alphabetical order, so the surrounding bytes — key
   order, exact whitespace — are not preserved verbatim, only the
   values. A timestamped backup of the pre-edit file is written before
   any change if you need the original byte-for-byte. If the file
   changes on disk between the moment the command reads it and the
   moment it would write it back — Claude Code itself, another tool, or
   your editor saving over it — the write is refused with an error and
   nothing is changed at all, rather than overwriting that change with
   an edit computed from the older content; re-run the command to apply
   it on top of the new content.
2. The whole state directory (`ledger.sqlite3` and its `-wal`/`-shm` files,
   `daemon.sock`, `daemon.pid`, `daemon.log`, `config.json`, `gateway.token`,
   `host_id`, `install.json` and **`shared-budget.json`**, so the monthly
   budget and its spend ledger are gone too) — **only** with `--yes` or an
   interactive "yes" confirmation, since it holds your only local record
   of estimate-vs-actual calibration history and deleting it is
   unrecoverable. Without confirmation the directory is left in place, and
   `uninstall` refuses (exit 1) if the directory still holds a `host-adapters`
   registration until you unregister it.
3. Nothing else, except what `install` and `uninstall` leave behind in
   `~/.claude`: one `settings.json.libra-backup-<timestamp>-<pid>` file per
   run that finds an existing `settings.json`, and `settings.json.horonom-write.lock` (Libra's own write lock). Keep
   or delete the backups; the backup written by your first `install` is your
   byte-identical original (later backups contain already-wired content), and
   `install --agent codex` leaves `~/.codex/hooks.json.libra-backup-*` files in
   the same way. The daemon binary itself is never deleted by
   `uninstall` — it was put in place by `cargo install`, so only `cargo
   uninstall libra-governor-cli` keeps cargo's own package bookkeeping
   consistent. When `install`'s own marker file proves this exact binary
   path was installed by `libra-governor install`, `uninstall` prints
   that command for you to run. The marker only records that
   `libra-governor install` ran from that path, so the v0.0.4 tarball binary
   also gets the `cargo uninstall` hint (a known limitation, also present on v0.0.5): delete the
   copied binary yourself instead.

Run `libra-governor doctor` afterward to confirm — it will report
"not installed."

## Known limitations

- **Corrections to the published v0.0.4 release notes** are listed in
  [`docs/release-notes/v0.0.4-corrections.md`](docs/release-notes/v0.0.4-corrections.md).
- **Shadow-decision/early-warning and multi-level custody accounting are
  not production-evidenced.** See "Capability status" above and
  [`docs/adr/0014-v0-0-3-go-scope-and-exclusions.md`](docs/adr/0014-v0-0-3-go-scope-and-exclusions.md).
- **Developer Preview, not a general release.** v0.0.4 is published as a
  Cooperative Preview for Apple Silicon macOS only (v0.0.5 tarball with sha256
  and no attestation; v0.0.4 has an attestation; see "Install" above); building
  from a local clone with `cargo install` is the other install path.
- **No Team Alpha / hosted control plane.** Shared team policy, a
  management console, and any cloud component are unbuilt — see
  HORO-1154/1159/1163/1165. Everything in the published releases runs
  entirely on your machine.
- **Upgrading directly from v0.0.1 needs one manual daemon restart** if
  Claude Code was already running before you upgraded. Try
  `libra-governor daemon stop` first; if it refuses because no pid record
  exists (the v0.0.1 daemon predates HORO-1380's pid-record write and
  cannot be identity-checked), fall back to `pkill -f "libra-governor
  daemon run"` for this one specific transition only (or just restart
  Claude Code). `doctor` will tell you if this applies. This is a
  one-time limitation of that specific transition — the v0.0.1 daemon
  predates the self-healing fix that makes every later upgrade automatic
  (see `experiments/v002_gate/README.md`).
- **The gateway's session-binding header is unverified against live
  Claude Code traffic** — see
  [`integrations/claude-code/README.md`](integrations/claude-code/README.md#known-limitation-the-session-binding-header-is-unverified).
- **No automated Completion Contract verification** — a task is never
  inferred "done" merely because the model stopped talking (MVP scope).
- **No telemetry, and no cross-machine sync unless you opt in** — every
  install's history is local to that machine; the opt-in metadata sync
  (`libra-governor sync`) sends only privacy-filtered task metadata to the
  endpoint you enrol, and is off until you enrol and approve it.
- Further limitations (task classification, cross-session merge, MCP
  surface, Contract correction UX) are listed in
  [`integrations/claude-code/README.md`](integrations/claude-code/README.md#what-this-integration-intentionally-does-not-do-yet).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for branch/commit/PR
conventions, and [`CLAUDE.md`](CLAUDE.md) for repository-specific agent
instructions. Build and test commands:

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

A real, runnable install/uninstall lifecycle smoke test lives at
[`scripts/smoke-test.sh`](scripts/smoke-test.sh) (not wired into CI —
see that script's own docs for why).

## Support Development

This project is free and open source. If it is useful to you and you would like to, you can voluntarily support its development on [Ko-fi](https://ko-fi.com/chisanan232). Horonom is not yet an incorporated company: contributions go to the individual maintainer's personal Ko-fi account, not to a registered company. Support is optional, is not a charitable donation, and does not come with priority support or other benefits.
