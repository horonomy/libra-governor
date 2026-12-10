# Egress inventory (HORO-2218)

Companion to [ADR-0026 "Egress inventory"](adr/0026-local-monthly-shared-budget.md).
Audited at `main` 7af0f89 across the Rust workspace, `providers/`, `scripts/`,
`integrations/`, `harness/`, `tools/` and `.github/workflows/`.

## Bottom line

- **Libra's own runtime has exactly three network-capable crates**:
  `crates/gateway` (opt-in, allowlisted LLM upstream), `crates/extension`
  (loopback-literal webhooks) and `crates/sync-client` (opt-in metadata sync,
  inert until the operator enrols; HORO-2912). Every other workspace crate has no network
  dependency and no client or socket-dial code, with one inbound-only
  exception: `crates/local-ui` (loopback dashboard listener, server-side
  `hyper`/`tokio` only, no client; source still scanned). A static test
  enforces this.
- **No telemetry, update checker, or batch/monthly upload exists.** Monthly
  upload is a separate, unbuilt workstream (ADR-0026).
- **Evidence export is local-only for every profile.** The adapter refuses
  every transport other than `LocalOnly`; `evidence-report` and
  `dogfood-evidence export` write local files and make no network call.
- **Not enforced by Libra:** Claude Code's own telemetry, WebFetch, and
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` are *host* traffic. Libra does
  not set or enforce them. `doctor` reports whether
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` is set (slice S8, HORO-2217):
  a non-empty value in its own environment and the key's presence in the
  `settings.json` env block; it never prints or interprets the value (a
  present key set to `0` or `false` does not mean traffic is disabled) or any
  other variable. `doctor`'s `telemetry`
  finding separately states that Libra itself has no telemetry code path.

> **Partly implemented (ADR-0028, HORO-2821/HORO-2822).** v0.0.6 adds a local
> dashboard listener and a second opt-in network client (metadata sync). The
> listener's HTTP layer (`crates/local-ui`) is started only by the foreground
> `libra-governor dashboard` subcommand (loopback, read-only, per-run token,
> stops on Ctrl-C or idle). The metadata sync client library and its daemon tick are
> implemented (HORO-2912) but cannot be enabled by an operator until the B3
> `sync enroll`/`approve` commands land; the "two opt-in clients" public claim
> (D7) changes only when B3 and the README/ADR-0026/`doctor` wording updates
> land. **Until then, the current truth is: one operator-enableable network
> client (the gateway); the sync client exists but is inert (`not_enrolled`).**
> Sync is **off by default** when it exists: nothing is sent unless an
> operator enrols and approves the exact field set.

## Authorized vs unauthorized

| Class | Status | Authorizer |
|---|---|---|
| LLM gateway traffic to the allowlisted upstream | Authorized, **opt-in** (off by default); carries prompts and responses by design because the agent routes them there | Operator sets `ANTHROPIC_BASE_URL` to the gateway and enables `[gateway]` |
| Loopback extension webhooks (business context, policy, events, outcome) | Authorized, opt-in; carries task/session ids, `repo_key`, `cwd`, outcome data, never prompt text (field set pinned in `crates/extension/src/wire.rs`) | Operator configures `[extensions]` |
| Operator-run provider processes (`providers/`) calling Jira/GitHub | Outside Libra's runtime; started and configured by the operator, not by the daemon | Operator |
| Telemetry, crash reports, update checks | **None exist** | n/a |
| Ledger/evidence batch upload (manual or monthly) | **Does not exist**; refused at config load by the adapter | n/a |
| Privacy-filtered task-metadata sync (`crates/sync-client`) | **Library and daemon tick implemented, not yet operator-enableable (B3).** Off by default; HTTPS only; no prompts, source, tool output, secrets, paths, repo, branch, hostname or OS user | Operator enrols and approves the field-set digest; founder mandate in HORO-2820 (ADR-0028) |
| Local dashboard listener (`crates/local-ui`) | **Implemented** (`libra-governor dashboard`). Foreground, read-only, loopback literal, per-run token; inbound only | Operator runs `libra-governor dashboard` |

## Pathways

| # | Pathway | Where | Destination rule | Authorized by | Can carry ledger/evidence/work data? | Pinning test |
|---|---|---|---|---|---|---|
| 1 | Gateway outbound HTTPS client | `crates/gateway/src/server.rs:99-121` (client), `proxy.rs:663-684` (URL build) | Scheme `https` (plaintext only for a flagged loopback literal), host must be in `upstream_host_allowlist` (default `api.anthropic.com`), no userinfo/path, port 443 unless opted in, redirects never followed, URL is config + constant route path only (`config.rs:272-305`) | Operator config and routing | Yes: request/response bodies and the upstream credential, by design. The ledger stores no body/header columns | `crates/gateway/tests/ssrf_and_config.rs`, `config.rs` unit tests, `proxy_lifecycle.rs` |
| 2 | Gateway listener | `crates/gateway/src/server.rs:146` | Bind address must be loopback (`config.rs:247`) | Operator | Inbound only | `ssrf_and_config.rs` (non-loopback bind) |
| 3 | Extension webhook client | `crates/extension/src/client.rs:86` (single `TcpStream::connect`, no redirects, no DNS name), reused by `dispatcher.rs:71` | URL host must be exactly `127.0.0.1` or `[::1]`, scheme `http`, no userinfo/query/fragment (`config.rs:195-241`) | Operator `[extensions]` | Yes, to a loopback process the operator runs (ids, `repo_key`, `cwd`, outcomes) | `crates/extension/src/config.rs` tests (including HORO-2218 spelling and smuggling cases on all three surfaces) |
| 4 | Daemon constructs the extension client | `crates/daemon/src/server.rs:221` | Uses only validated config from #3 | Operator | As #3 | as #3, `crates/daemon/tests/extension_integration.rs` |
| 5 | Secret/credential helper subprocesses | `crates/gateway/src/credential.rs:143`, `crates/extension/src/secret.rs:113` | Operator-chosen program; Libra imposes no network rule on it | Operator config | Receives no ledger data; returns a secret | `credential.rs`/`secret.rs` unit tests (behaviour, not egress) |
| 6 | Quota-source executable | `crates/quota-observation/src/runner.rs:234` | Operator-chosen host CLI, environment cleared | Operator | None sent by Libra; host CLI's own traffic is host traffic | `quota-observation` conformance tests |
| 6a | Corporate-budget connector executable (HORO-2570) | `crates/corporate-budget/src/client.rs:301` (the only caller of `oneshot_runner::run_one_shot` for this capability; the daemon reaches it through `crates/daemon/src/enterprise_budget.rs`) | Operator-registered absolute executable and fixed args, digest-measured and approved, environment only `LANG`/`LC_ALL=C.UTF-8`, one request frame in and one reply frame out (64 KiB reply cap); no network code in Libra | Operator (`corporate-budget approve --yes --expect <fingerprint>`; a changed digest fails closed until re-approved) | Yes, by design, to the operator's own authority: installation id, pool binding, lane reference, amounts, request ids, basis, pricing version. Never prompt, source or tool output. The connector's own network traffic is the operator's | `egress_static_guard` (unchanged; it shows Libra has no network client or socket of its own, not what an operator's connector does), `the_corporate_budget_never_references_quota_observation_or_a_provider_snapshot`, `corporate-budget` crate client and identity tests |
| 7 | Launch wrapper child | `crates/cli/src/run_cmd.rs:398` | Runs the user's own command unchanged | User | Child inherits the environment; its traffic is the user's | `launch_run.rs` |
| 8 | Codex app-server child | `crates/cli/src/codex_app_server_client.rs:121` | Spawns the operator's `codex`; talks to it over stdio | Operator | Stdio only; Codex's own network is host traffic | `codex_verify_trust_never_implicit.rs` |
| 9 | Daemon IPC | `crates/cli/src/client.rs:57`, `crates/daemon/src/server.rs:396` | Unix-domain socket only | n/a (local) | Local | daemon tests |
| 10 | Daemon self-spawn / process control | `crates/cli/src/client.rs:170`, `daemon_cmd.rs:290-454` (`kill`, `ps`, `sh`) | Local processes | n/a | No | n/a |
| 10a | Daemon host-adapter launches | `crates/daemon/src/host_runtime/exec.rs:96-101` (`VerifiedLaunch`), `:353` (`execve`), `:931-935` (`fork`) | Runs a recorded, trust-verified executable; Libra applies no network rule to the child | Operator trust decision | Child receives only its launch request; the child's own traffic is host traffic | `crates/daemon/tests/execution_owner.rs`, `host_registry_dispatch.rs` |
| 11 | Evidence export | `crates/cli/src/evidence_report_cmd.rs`, `dogfood_evidence_cmd.rs`, `crates/evidence-adapter/src/adapter.rs:56-100` | `TransportPolicy::LocalOnly` only; `ManualWindow`/`MonthlyWindow` refused at config load | n/a | Writes local files only | `adapter_fixtures.rs` (DFC-ADAPT-08 and the exhaustive HORO-2218 test), `no_network_symbols.rs` in `evidence-adapter` and `quota-source`, module scans in the two CLI files, `evidence_report_privacy.rs` |
| 12 | Python providers | `providers/common/safe_https_client.py`, `providers/jira/`, `providers/github/` | Operator-supplied base URL, https, SSRF-validated and IP-pinned; inbound side loopback-only | Operator starts them | Jira/GitHub lookups and outcome posts | `providers/common/test_safe_https_client.py`, `test_libra_provider_runtime.py` |
| 13 | `scripts/install.sh` | `scripts/install.sh:69` (`cargo install --path crates/cli --locked`) | Builds from a local clone, but cargo fetches crates from the registry, so this **does hit the network**; the script has no download code of its own | **Operator action**, not runtime | Registry fetch only; sends no ledger data | `crates/cli/tests/install_script.rs` (help only) |
| 14 | `harness/two-principal/Dockerfile` | `apt-get update`/`install` at line 67 | Image build for the dev harness | Developer | Not shipped | n/a |
| 15 | `experiments/phase0` (Python) | `experiments/phase0/src/phase0/sources/swebench.py`, `s3_trajs.py` (dataset sources) | Workspace-excluded research code | Researcher | Not shipped | n/a |
| 16 | CI/release workflows | `.github/workflows/*` | GitHub-hosted | Maintainers | Not part of the shipped runtime | n/a |
| 17 | Dashboard listener (implemented in `crates/local-ui`, started by the `dashboard` subcommand) | `crates/local-ui` served from `crates/cli/src/dashboard_cmd.rs` | Literal `127.0.0.1` (optionally `[::1]`), ephemeral port, Host allowlist, bearer token, GET/HEAD only, no CORS (ADR-0028 D2) | Operator runs the subcommand; exits on Ctrl-C or 30 min idle | Inbound only; serves read-only ledger-derived metadata to the local browser; no client | `crates/local-ui` unit tests (loopback-only bind, Host/Origin/method gates, token, caps, idle exit); guard asserts `hyper`/`hyper-util` features exclude `client` and scans `local-ui` source |
| 18 | Metadata sync client (HORO-2912, **library and tick implemented; not operator-enableable until the B3 `sync enroll`/`approve` commands land, so it is inert in this build**) | `crates/sync-client`, called in process by `crates/daemon/src/sync_tick.rs` (no `SyncLease`/`SyncAck` messages, no `PROTOCOL_VERSION` bump; ADR-0028 D6 amended) | HTTPS only (plaintext only to a loopback literal behind the dev flag, unreachable from the CLI), host pinned at enrolment, base URL + fixed `/v1/ingest/batches`, redirects never followed (any 3xx is a failed delivery), TLS roots are the webpki roots plus the operator's optional `sync enroll --ca-file` certificates for that one enrolled endpoint only (never replacing the defaults, name checks on; ADR-0028 D11; `crates/sync-client/src/trust.rs`, `sync_tick.rs` `read_ca`), no proxy, **resolved-address deny-list checked at every connect** and the client connects to the checked address (loopback, unspecified, link-local incl. `169.254.169.254`, private, CGNAT, multicast, broadcast, reserved, documentation, NAT64, 6to4, Teredo, embedded IPv4), 512 KiB request / 256 KiB response caps, 10 s connect / 30 s request timeouts, capped exponential backoff with jitter (15 min ceiling) | Operator `sync enroll` + approval of the field-set digest (B3); **off by default** (`not_enrolled`: no row is queued and the tick is one `SELECT`). **Linkage note:** the daemon now always links the hyper/rustls client stack and always starts the (inert-when-off) 30 s `sync_tick` thread; enabling sync is the only thing that makes it connect | Yes, by design: closed task-record metadata only (`libra.sync.task-record/0.2`, `schemas/sync/0.2`, `additionalProperties: false`; since HORO-2936 G2 it adds the `replan` and `admission` blocks, which hold only integers and closed enum names, never a detail, provider id, reason or amount). An installation approved under 0.1 sends nothing until the operator approves the new digest. Never prompts, source, tool output, secrets, paths, repo, branch, hostname, OS user | `crates/sync-client/src/policy.rs` (every range), `src/client.rs` (endpoint, credential redaction), `tests/fake_ingest.rs` (loopback fake server: D9 table, redirect not followed, proxy env ignored, caps, no credential leak), `crates/daemon/src/sync_tick.rs` tests (every response action), `egress_static_guard.rs` |

Checked and absent: `reqwest`, `ureq`, `curl`, `isahc`, `surf`, `attohttpc`,
`tungstenite`, `native-tls`, `openssl` (none in `Cargo.lock`); `UdpSocket`,
`lookup_host`, `to_socket_addrs`; `Command::new` of `curl`/`wget`/`ssh`/`scp`/
`git`/`nc`; any background timer that phones home.

## What is enforced by code and tests

- Static guard `crates/cli/tests/egress_static_guard.rs` (runs in `cargo test`):
  - manifests are read structurally with `cargo metadata --no-deps --offline`,
    so inline and multi-line tables, multi-line `features` arrays,
    `package =` renames, `workspace = true` inheritance and target-specific
    tables are all resolved by cargo. No workspace crate other than `gateway`
    and `extension` may depend on a network-capable crate (an explicit list
    plus the `opentelemetry*`, `sentry*`, `aws-*`, `gix*`, `hickory-*` families;
    `tokio` with `net` or `full`; `nix` with `socket`/`net`). The one exception
    is the `daemon` dev-dependencies `hyper`, `hyper-util` and `tokio`, used to
    host a loopback fake provider in integration tests (not linked into the
    shipped binary);
  - no other crate's `src/`, `tests/`, `benches/`, `examples/`, `build.rs`
    contains, after whitespace removal (so line breaks inside a path do not
    hide it), a client constructor, socket dial (including `libc::connect`,
    `libc::getaddrinfo`, `rustix::net`), DNS lookup call, a `Command::new` of
    a network program (`curl`, `wget`, `ssh`, `git`, `gh`, `pip`, ...), or of a
    shell/interpreter/`cargo` given network-looking arguments;
  - `ProviderClient`, `post_signed`, `libra_governor_extension::client` and
    `libra_governor_gateway::server` may be named outside `gateway`/`extension`
    only in `crates/daemon/src/server.rs` (the allowlist is checked for
    staleness). `daemon` and `cli` link `gateway` and `extension`, so their
    binaries are network-capable transitively; the guard constrains who may
    call the entry points, not that linkage;
  - `Cargo.lock` contains none of the forbidden HTTP-client, TLS, telemetry
    and cloud-SDK crate names (a name-based check, not a dependency-tree walk);
  - only `daemon` and `cli` may depend on `gateway`/`extension`;
  - every `crates/*` directory is a workspace member.
- Gateway and extension destination rules and the evidence transport policy,
  as pinned by the tests in the table.

## Guard changes (ADR-0028 D4)

Delivered with the `local-ui` crate (HORO-2822):

- `local-ui`: **not** in `SOURCE_ALLOWLIST` (its source stays scanned); in
  `DEP_ALLOWLIST` for `hyper`, `hyper-util` and `tokio` (normal) only; an
  assertion fails if its `hyper`/`hyper-util` declare a `client`-bearing
  feature (or `full`); negative fixtures prove the guard fails for a hyper
  `client` feature and for `hyper::client` / `hyper_util::client` source.
- `libra_governor_local_ui::serve` is in `ENTRY_POINTS`, allowlisted only in
  `crates/cli/src/dashboard_cmd.rs` (the dashboard subcommand). The
  subcommand's real-socket checks (curl against the printed URL, connection
  cap) live in `scripts/dashboard-smoke.sh`, outside the scanned Rust
  sources, because the guard bans dialing sockets and `curl` subprocesses in
  `crates/cli/tests`; the guard was not relaxed for them.

Delivered with the sync client (HORO-2912):

- `sync-client`: holds a real client, so it is in `DEP_ALLOWLIST` (normal and
  dev) **and** `SOURCE_ALLOWLIST`, like `gateway`; only `daemon` and `cli` may
  depend on it. Its destination rules are pinned by its own tests (see row 18).
- `libra_governor_sync_client` is in `ENTRY_POINTS`, allowlisted only in
  `crates/daemon/src/sync_tick.rs`; a negative control proves any other file
  naming it fails the guard.
- Public claim after B3 and the wording updates: **two opt-in network clients**
  (gateway, metadata sync), both default-off.

## What is NOT enforced

- The guard is textual. Known limits: a type aliased with `use ... as`, a
  command string built at runtime, an operator-configured helper program, a
  child process's own traffic, a renamed or vendored copy of a forbidden crate
  in `Cargo.lock` (the lock check is name-based), and the dependencies of the
  allowlisted crates beyond their reviewed stack.
- `gateway` and `extension` source are exempt from the source scan; their
  behaviour is pinned by their own tests, not by the guard.
- The gateway allowlist is operator-extensible; an operator who adds a host
  authorizes it. `localhost` is accepted as a loopback name for the opt-in
  plaintext upstream (and still needs to be allowlisted), so it relies on
  local name resolution; the extension surfaces refuse it. The gateway's
  `is_loopback_host` accepts all of `127.0.0.0/8` (and `::1`) plus `localhost`;
  the extension accepts only the literals `127.0.0.1` and `[::1]`.
- The corporate/personal `Profile` is a data stamp on exported events. It
  changes no network behaviour; non-local transport is refused for every
  profile because the adapter config has no profile input at all.
- Claude Code telemetry, WebFetch and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`
  are not enforced by Libra. `doctor` reports only whether
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` is set (slice S8, HORO-2217;
  delivered, reporting only; non-empty in the process environment, key present
  in `settings.json`, value never printed or interpreted). Telemetry and WebFetch are
  neither read nor reported.
- Nothing prevents a user from pointing the agent at a different base URL;
  the gateway only governs traffic routed through it.

## Changing the allowlists

Editing `DEP_ALLOWLIST`, `SOURCE_ALLOWLIST`, `FALSE_POSITIVE_EXCEPTIONS` or
`GATEWAY_EXTENSION_DEPENDENTS` in the guard is a deliberate egress decision:
update this document and ADR-0026 in the same change.
