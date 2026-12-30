//! The daemon's Unix-socket accept loop and per-request dispatch.
//!
//! # Concurrency model
//!
//! Single-threaded, serial accept loop: the daemon handles one
//! connection fully (read request, do the work, write response, close)
//! before accepting the next. MVP 1.0's expected request rate — one
//! `Preflight` per submitted prompt, one `Status` per statusline refresh
//! — never approaches a level where serial handling is a bottleneck, and
//! staying single-threaded avoids sharing `rusqlite::Connection` (not
//! `Sync`) across threads, which the ledger crate's own docs call out as
//! "one `LedgerStore` per thread/process." A future ticket can move to a
//! thread-per-connection model with a connection pool if request volume
//! ever justifies the added complexity.
//!
//! # Spawn-if-absent / stale-socket detection
//!
//! [`bind_or_detect_running`] implements the race-safe "am I the only
//! daemon" check: bind the socket path first. `AddrInUse` does not by
//! itself mean a live daemon owns it — a prior daemon that crashed
//! leaves its socket file behind. So on `AddrInUse` this process tries
//! to *connect* to the path: a successful connect proves a peer is
//! actually listening (this process loses the race, exits cleanly); a
//! failed connect proves the file is stale (unlinked, and bind retried
//! exactly once). Binding is never preceded by an unconditional unlink —
//! that would let a slow-starting live daemon's socket be deleted out
//! from under it.

use std::io::{BufRead, BufReader, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::OnceLock;

use libra_governor_domain::{
    apply_business_context, apply_external_approval, completion_reserve_for, evaluate_hysteresis,
    possible_tool_loop, propose_runtime_decision, tool_call_count_is_material, AccountId,
    Admission, AttestationSource, BusinessContextSummary, CacheClass, CompletionContract,
    CompletionCriterion, Estimate, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
    ExternalApproval, ExternalVerdict, HysteresisOutcome, PersistedPins, PlanId, Policy,
    PolicyPresetInputs, ProgressEvidence, RegimeKey, RegimeProvenance, RemainingEstimate, ReplanId,
    ReplanReason, ReplanRecord, ReplanTriggerKind, ReservationClass, ReservationState,
    ResourceAmount, ResourceKind, Shadow, SpendScope, TaskId, ABSOLUTE_TOOL_CALL_COUNT_FALLBACK,
    DEFAULT_LOOP_STREAK_THRESHOLD,
};
use libra_governor_estimator::{
    admission_replay, build_report, duration_coverage, estimate_bucketed, remaining_bucketed,
    typical_tool_call_count_from_counts, AdmissionPolicy,
};
use libra_governor_extension::{
    AdmissionEventData, ApprovalEventData, BusinessContextEventRef, BusinessContextRequest,
    EventEnvelope, EventKind, ExternalApprovalEventRef, OutcomeEventData, PolicyWebhookRequest,
    ProviderClient, ValidatedEventsConfig, ValidatedSurfaceConfig, WireVerdict,
    MAX_ADVISORY_CRITERIA, MAX_ADVISORY_CRITERION_CHARS,
};
use libra_governor_ledger::{BusinessContextInsert, LedgerStore, ReserveOutcome, ReserveRequest};
use libra_governor_protocol::{
    wire, AdmissionPolicyReport, BudgetPosture, BudgetSnapshot, CalibrationReportResult,
    ConfiguredBudget, DoctorResult, FinalizeOutcome, FinalizeResult, GatewayStatusResult,
    OutcomeRecordedOutcome, OutcomeRecordedResult, PreflightResult, ReconSummary, ReplanState,
    Request, RequestEnvelope, Response, ResponseEnvelope, StatusResult, TaskSummary,
    PROTOCOL_VERSION,
};

use crate::{
    contract, extension_authority, features, gateway_authority, log, recon, recon::ReconBudget,
};

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ledger error: {0}")]
    Ledger(#[from] libra_governor_ledger::LedgerError),
    #[error("wire error: {0}")]
    Wire(#[from] wire::WireError),
    #[error("another daemon is already running at {0}")]
    AlreadyRunning(PathBuf),
    /// Only reachable if a `Policy`/projected-amount pairing is
    /// internally inconsistent (e.g. a hand-built `Policy` that bypassed
    /// [`Policy::validated`]) — every `Policy` this daemon constructs
    /// itself goes through validation, so this is a defensive path, not
    /// an expected one (HORO-1141).
    #[error("policy evaluation error: {0}")]
    Policy(#[from] libra_governor_domain::PolicyEvaluationError),
    /// Only reachable if serializing an already-in-memory, well-typed
    /// value (an `ExecutionOutcome` or a `Vec<String>` of evidence
    /// references) somehow fails — `serde_json` has no real failure mode
    /// for these types, so this is a defensive path (HORO-1174), same
    /// spirit as [`Self::Policy`] above.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub ledger_path: PathBuf,
    pub log_path: PathBuf,
    pub recon_budget: ReconBudget,
    /// Cooldown and max-auto-replan-count controls (HORO-1139) — see
    /// `libra_governor_domain::ReplanHysteresisConfig` docs.
    pub replan_hysteresis: libra_governor_domain::ReplanHysteresisConfig,
    /// The admission [`Policy`] every task's [`TaskBudget`][libra_governor_domain::TaskBudget]
    /// is initialized from at its first `Preflight` (HORO-1141 — the
    /// first real wiring of HORO-1137's `Policy::evaluate` into the
    /// daemon). See [`default_admission_policy`] for the shipped
    /// default.
    pub policy: Policy,
    /// Whether the budgets this daemon initializes are bounded for the
    /// task's lifetime or only per turn (HORO-1727 S4). Held here, not on
    /// [`Policy`], so `policy_json` stays the single record of the limits;
    /// the scope is persisted per task in `task_budgets.lifetime_bounded`
    /// and honored from there.
    pub lifetime_scope: libra_governor_domain::LifetimeScope,
    /// How long a reservation may stay `Active` before startup/opportunistic
    /// reconciliation reclaims it (HORO-1141) — see
    /// [`reconcile_stale_reservations`].
    pub reservation_ttl_secs: u64,
    /// The optional enforcement gateway (HORO-1144). `None` — the
    /// default — means no gateway: the daemon serves hooks and the
    /// statusline exactly as before, and every spend gate stays advisory.
    ///
    /// Runtime-gated rather than feature-gated on purpose. A Cargo
    /// feature on a security-critical path produces a configuration that
    /// is never compiled in CI and therefore never tested; as an
    /// `Option`, the enforcement code is compiled, linted, and tested on
    /// every build whether or not a given user turns it on. See ADR 0003
    /// §1.
    pub gateway: Option<libra_governor_gateway::config::GatewayConfig>,
    /// Live counters for a running gateway, shared with it so
    /// `GatewayStatus` can render them. Present even when no gateway is
    /// configured, in which case every counter stays zero.
    pub gateway_stats: std::sync::Arc<libra_governor_gateway::stats::GatewayStats>,
    /// Header naming the agent session a gateway request belongs to. See
    /// `libra_governor_gateway::proxy::DEFAULT_SESSION_HEADER` and the
    /// known limitation in `integrations/claude-code/README.md`.
    pub gateway_session_header: String,
    /// The optional local extension points (HORO-1174): Business Context
    /// Provider, Policy Webhook, and signed event delivery. `None` — the
    /// default — means every extension surface is off. Raw/unvalidated,
    /// mirroring `gateway`'s field above; see [`ExtensionRuntime`] for
    /// the validated, cached-at-first-use form actually used at request
    /// time.
    pub extensions: Option<libra_governor_extension::ExtensionConfig>,
    /// Lazily built and cached on first access (by [`extension_runtime`])
    /// — validating an `[extensions]` block resolves each configured
    /// `secret_command` by spawning a subprocess, which must happen once
    /// at startup, never per-request. [`serve`] forces this exactly once,
    /// before the accept loop begins, by calling [`start_extensions`].
    pub extension_runtime: OnceLock<ExtensionRuntime>,
    /// How often (in seconds) `handle_tool_invoked` recomputes the
    /// progressive remaining-work estimate and records a shadow decision
    /// even when neither of the existing material-event gates (loop/
    /// count signal) fired (HORO-1669). `Request::ToolInvoked`'s own
    /// protocol docs commit to staying cheap enough not to add
    /// perceptible latency to every tool call, so the progressive
    /// recomputation runs on this cadence instead of on every call. The
    /// remaining estimate can be up to this many seconds stale; every
    /// recorded shadow decision carries its own `decided_at`, so a later
    /// evidence-gate ticket can measure empirically whether that
    /// staleness ever mattered.
    pub progressive_interval_secs: u64,
    /// The optional set of trusted Outcome Provider signing keys
    /// (HORO-1727 Decision 1 / ADR-0017). `None` in every production
    /// deployment today — `crates/cli/src/daemon_cmd.rs::run` is the one
    /// real daemon entry point and hardcodes `None` here; nothing derives
    /// this from the loaded `config.json` (`config_file::load_overrides`
    /// has no corresponding field at all, so a config file structurally
    /// cannot populate it). Even when `Some`, see
    /// `crate::outcome_authority_wiring` module docs for why this still
    /// does not satisfy Decision 1 on a same-OS-user deployment — it
    /// proves verification logic only, not principal separation.
    pub outcome_authority: Option<libra_governor_extension::OutcomeAuthorityConfig>,
    /// The opt-in launch-gate admission primitive (HORO-1766). `None` —
    /// the default — means no `[launcher]` section was present in
    /// `config.json`: every `Launch::Admit` answers `Unavailable {
    /// reason: not_enabled }` (ADR-0020: off by default). See
    /// `crate::launch_gate` module docs.
    pub launch_gate: Option<crate::launch_gate::LaunchGateConfig>,
    /// The local monthly shared budget (HORO-2195, ADR-0026), loaded from
    /// `<state_dir>/shared-budget.json` at start. `Default` is absent: the
    /// shared-budget path is then never consulted and every other request
    /// behaves exactly as before. Shared (`Arc`) so the gateway thread
    /// consults the same hot-reloaded file and clock as the request handler.
    pub shared_budget: std::sync::Arc<crate::shared_budget::SharedBudgetRuntime>,
}

/// Default [`DaemonConfig::progressive_interval_secs`] — see that
/// field's docs for the latency trade-off this cadence exists to honor.
pub const DEFAULT_PROGRESSIVE_INTERVAL_SECS: u64 = 60;

/// The validated, ready-to-use extension surfaces, built once by
/// [`extension_runtime`] and cached on [`DaemonConfig::extension_runtime`]
/// for the life of the daemon process. See that field's docs for why this
/// must not be re-validated per request.
pub struct ExtensionRuntime {
    pub business_context_provider: Option<ValidatedSurfaceConfig>,
    pub policy_webhook: Option<ValidatedSurfaceConfig>,
    pub events: Option<ValidatedEventsConfig>,
    /// `None` when `config.extensions` was `None` (nothing configured —
    /// not an error), or when the internal Tokio runtime could not be
    /// built (a real, if exceedingly rare, failure — logged and treated
    /// as "no extensions available", matching this daemon's fail-open
    /// doctrine).
    pub client: Option<ProviderClient>,
    /// The validation error, if `config.extensions` was `Some` but
    /// rejected. Cached, not re-derived — see
    /// [`libra_governor_protocol::DoctorResult::extension_config_error`]
    /// docs for why `Doctor` reports this cached value rather than
    /// re-running validation (which would re-spawn every configured
    /// secret command on every `doctor` call).
    pub config_error: Option<String>,
}

fn build_extension_runtime(config: &DaemonConfig) -> ExtensionRuntime {
    let Some(raw) = config.extensions.clone() else {
        return ExtensionRuntime {
            business_context_provider: None,
            policy_webhook: None,
            events: None,
            client: None,
            config_error: None,
        };
    };

    match libra_governor_extension::validate(raw) {
        Ok(validated) => {
            let client = match ProviderClient::new() {
                Ok(client) => Some(client),
                Err(e) => {
                    log::append_line(
                        &config.log_path,
                        &format!("extensions: could not build the provider client — {e}"),
                    );
                    None
                }
            };
            ExtensionRuntime {
                business_context_provider: validated.business_context_provider,
                policy_webhook: validated.policy_webhook,
                events: validated.events,
                client,
                config_error: None,
            }
        }
        Err(e) => {
            log::append_line(
                &config.log_path,
                &format!("extensions disabled: configuration rejected — {e}"),
            );
            ExtensionRuntime {
                business_context_provider: None,
                policy_webhook: None,
                events: None,
                client: None,
                config_error: Some(e.to_string()),
            }
        }
    }
}

/// The validated extension runtime, built and cached on first access. See
/// [`DaemonConfig::extension_runtime`] docs.
fn extension_runtime(config: &DaemonConfig) -> &ExtensionRuntime {
    config
        .extension_runtime
        .get_or_init(|| build_extension_runtime(config))
}

// Secret-command validation must happen outside the owner effect transaction.
pub(crate) fn prepare_execution_extensions(config: &DaemonConfig) {
    let _ = extension_runtime(config);
}

/// The default per-turn cold-start request (HORO-1727 Decision B) — see
/// [`default_turn_bound`] for the full derivation.
///
/// # Derivation
///
/// Directly recomputed from this machine's real local Claude Code
/// transcripts under `~/.claude/projects`, using the NOW-CORRECTED
/// HORO-1882 usage scanning (dedup by `message.id`, per-field max — see
/// `crates/daemon/src/usage.rs`), not from the stale pre-fix 487,836/
/// 552,391 figures the original architecture investigation measured, and
/// not from a `/2.2` correction-factor estimate: real local transcripts
/// were available, so this is ground truth under the fixed scanner rather
/// than an approximation of it.
///
/// Method: every `*.jsonl` transcript under `~/.claude/projects` (4,795
/// files at time of measurement) was scanned; each file's assistant
/// `message.usage` records were deduplicated by `message.id` (per-field
/// maximum across repeats — the exact HORO-1882 rule), segmented into
/// "turns" at each real (non-tool-result) user message — approximating
/// one Stop-to-Stop receipt window — and each turn's fresh-token total
/// (`input + cache_creation + output`, excluding cache reads, matching
/// [`crate::usage::TurnUsage::fresh_tokens`]) was recorded. Over 16,554
/// such turns: p50 ~16,268, **p80 ~120,700**, p90 ~236,740, **p95
/// ~385,407**, max ~13,991,391 (one extreme outlier — a long batch/looped
/// session, not representative of a single real turn).
///
/// `120_000` is chosen just under the measured p80 (120,700) and,
/// deliberately, just under [`default_admission_policy`]'s own `balanced`
/// elastic ceiling (125,000 = 100,000 × 1.25): a cold-start turn request
/// at or above that elastic ceiling would make every brand-new task's
/// very first preflight trip the *lifetime* elastic band before the turn
/// ceiling is ever reached, which is a behavior change to the lifetime
/// check this ticket must not make (Decision B is additive-only). See
/// `docs/adr/0021-turn-scoped-resource-ceiling.md` for the full
/// cold-start-regression analysis this constant was picked to avoid.
pub const DEFAULT_TURN_COLD_START_REQUEST_TOKENS: u64 = 120_000;

/// The default per-turn ceiling (HORO-1727 Decision B) — the hard limit a
/// single turn's own projected request may never exceed, independent of
/// the task's lifetime envelope. See [`DEFAULT_TURN_COLD_START_REQUEST_TOKENS`]
/// for the measurement this is derived from.
///
/// `400_000` sits above the measured p95 (~385,407) — rounded up to a
/// clean number for headroom above typical heavy turns (a large refactor,
/// a wide multi-file search) — while remaining far below the ~13.99M
/// outlier turn, which this ceiling is specifically meant to catch (an
/// unbounded loop or runaway tool-call chain, not legitimate single-turn
/// work).
///
/// # Scope and the cache-read exclusion caveat
///
/// This ceiling is checked **only at preflight**, against one turn's own
/// projected request — never against committed lifetime spend (that stays
/// `config.policy.resource`'s job, untouched by this ticket). The amount
/// it is measured in is **fresh tokens only** (input + cache-creation +
/// output): a cache *read* that re-presents an already-ingested,
/// already-paid-for prefix is excluded by construction (see
/// `crates/daemon/src/usage.rs` module docs), so this ceiling is not a
/// guarantee of this turn's total upstream billing cost — a turn with a
/// huge cache-read volume but modest fresh-token volume can legitimately
/// bill far more than this ceiling's own number while still admitting
/// cleanly, because that re-read spend is not what this check measures.
pub const DEFAULT_TURN_CEILING_TOKENS: u64 = 400_000;

/// Compiles [`DEFAULT_TURN_COLD_START_REQUEST_TOKENS`]/
/// [`DEFAULT_TURN_CEILING_TOKENS`] into a [`libra_governor_domain::TurnBound`]
/// — the default every deployment with no explicit `[policy]` override in
/// `config.json` gets attached to its admission policy (HORO-1727
/// Decision B). See the two constants' own docs for the full derivation.
pub fn default_turn_bound() -> libra_governor_domain::TurnBound {
    libra_governor_domain::TurnBound {
        cold_start_request: ResourceAmount::Tokens(DEFAULT_TURN_COLD_START_REQUEST_TOKENS),
        ceiling: ResourceAmount::Tokens(DEFAULT_TURN_CEILING_TOKENS),
    }
}

/// The resource target (tokens) and time target (seconds) of
/// [`legacy_bounded_policy`], shared with `config_file` so a `[policy]`
/// table that names only `preset` cannot drift from the built-in default.
pub const DEFAULT_RESOURCE_TARGET_TOKENS: u64 = 100_000;
pub const DEFAULT_TIME_TARGET_SECS: u64 = 3600;

/// The default admission [`Policy`] every task's budget is initialized
/// from when no per-task policy override exists yet (no such override
/// surface exists as of HORO-1141 — every task uses this one policy).
/// `resource_target` is denominated in [`libra_governor_domain::ResourceAmount::Tokens`]:
/// the only resource figure this system can honestly report today is a
/// token count (Claude Code's hook payloads expose no cost/USD data —
/// see `ExecutionReceipt::provider` docs), so pricing every task budget
/// in USD would fabricate a conversion nothing here can back up.
///
/// Constructed from fixed, known-valid inputs, so the `Policy::balanced`
/// validation this calls (and the `with_turn_bound` attached on top, per
/// HORO-1727 Decision B) can never actually fail in practice — `.expect`
/// documents that invariant rather than propagating a `Result` that has
/// no real failure mode for a caller to handle.
pub fn default_admission_policy() -> Policy {
    legacy_bounded_policy()
}

/// The lifetime-bounded admission policy (HORO-1727 S2): `balanced`, a
/// 100k-token target and the turn bound. It is named so every site that
/// must stay bounded regardless of the no-config default (HORO-1727 S4)
/// can say so; [`default_admission_policy`] is the single seam S4 edits.
pub fn legacy_bounded_policy() -> Policy {
    Policy::balanced(PolicyPresetInputs {
        resource_target: ResourceAmount::Tokens(DEFAULT_RESOURCE_TARGET_TOKENS),
        time_target_secs: DEFAULT_TIME_TARGET_SECS,
        quality_floor: CompletionContract::first(vec![CompletionCriterion::required(
            "required verification (tests/build/lint) passes",
        )]),
    })
    .expect("legacy_bounded_policy's hardcoded inputs are always valid")
    .with_turn_bound(default_turn_bound())
    .expect("default_turn_bound's hardcoded constants are always valid against this policy")
}

/// Binds `socket_path`, handling the stale-vs-live detection documented
/// on this module. Returns the bound listener, or
/// [`DaemonError::AlreadyRunning`] if a live daemon already holds it.
///
/// The socket file is hardened to owner-only (`0600`) immediately after
/// each successful `bind` (HORO-1146 security review finding #5) —
/// defense in depth on top of the containing state directory's own
/// `0700` mode (`libra_governor_daemon::paths::ensure_state_dir`), which
/// is the real boundary protecting the brief window between `bind`
/// creating the file and this function's own `chmod` running.
pub fn bind_or_detect_running(socket_path: &PathBuf) -> Result<UnixListener, DaemonError> {
    match UnixListener::bind(socket_path) {
        Ok(listener) => {
            harden_socket_permissions(socket_path)?;
            Ok(listener)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(socket_path).is_ok() {
                return Err(DaemonError::AlreadyRunning(socket_path.clone()));
            }
            // Stale socket file with no listener behind it: remove and
            // retry exactly once. If a third process wins this narrow
            // window, its bind succeeds and ours below fails loudly
            // rather than silently — acceptable for MVP 1.0's
            // single-user local scope (documented known limitation).
            std::fs::remove_file(socket_path)?;
            let listener = UnixListener::bind(socket_path)?;
            harden_socket_permissions(socket_path)?;
            Ok(listener)
        }
        Err(e) => Err(e.into()),
    }
}

fn harden_socket_permissions(socket_path: &PathBuf) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
}

/// Reclaims every reservation left `Active` past its `expires_at`
/// (HORO-1141) — the crash/restart reconciliation path: a reservation
/// issued by a process (a hook invocation, or this same daemon) that
/// then crashed without settling or releasing it would otherwise stay
/// `Active`, and its drawn Completion Reserve unrestored, forever.
/// Called once at daemon startup (before the accept loop begins — see
/// [`serve`]) and again opportunistically at the top of every
/// `Preflight` (see `handle_preflight`) so a long-lived daemon process
/// stays honest without a dedicated timer thread. Errors are logged, not
/// propagated — reconciliation failing must never take the whole daemon
/// down.
pub(crate) fn reconcile_stale_reservations(ledger: &mut LedgerStore, config: &DaemonConfig) {
    let now = time::OffsetDateTime::now_utc();
    match ledger.expire_stale_reservations(now) {
        Ok(expired) if !expired.is_empty() => {
            let restored: f64 = expired.iter().map(|r| r.drawn_from_reserve.as_f64()).sum();
            log::append_line(
                &config.log_path,
                &format!(
                    "startup reconciliation: expired {} stale reservation(s), restored {restored} \
                     to their completion reserve(s)",
                    expired.len()
                ),
            );
        }
        Ok(_) => {}
        Err(e) => {
            log::append_line(&config.log_path, &format!("reconciliation error: {e}"));
        }
    }
}

/// Whether a gateway is ACTUALLY running, not merely configured. Per-request gateway reservations
/// replace the plan-level work envelope only while a gateway runs to make them: if the configured
/// gateway failed to start (bad credential command, bind error) or has stopped, nothing else holds
/// the task's work envelope, so the plan-level reservation must still be written (HORO-3139 / T07).
fn gateway_is_running(config: &DaemonConfig) -> bool {
    config.gateway.is_some()
        && config.shared_budget.gateway_run() != crate::shared_budget::GatewayRun::Stopped
}

/// Runs the daemon's blocking accept loop against an already-bound
/// listener. Returns only on an unrecoverable I/O error accepting a new
/// connection; per-connection errors are caught and logged, never
/// propagated (one bad request must not take the daemon down).
pub fn serve(listener: UnixListener, config: &DaemonConfig) -> Result<(), DaemonError> {
    serve_with_tick(
        listener,
        config,
        crate::enterprise_tick::TickConfig::default(),
    )
}

/// [`serve`] with an explicit cadence for the enterprise reconcile tick.
pub fn serve_with_tick(
    listener: UnixListener,
    config: &DaemonConfig,
    tick: crate::enterprise_tick::TickConfig,
) -> Result<(), DaemonError> {
    serve_with_ticks(
        listener,
        config,
        tick,
        crate::sync_tick::SyncTickConfig::default(),
    )
}

/// [`serve_with_tick`] with an explicit metadata-sync tick too. Exists so a test can drive the
/// real accept loop with a short sync period (and loopback allowed) instead of the 30 s default.
pub fn serve_with_ticks(
    listener: UnixListener,
    config: &DaemonConfig,
    tick: crate::enterprise_tick::TickConfig,
    sync_tick: crate::sync_tick::SyncTickConfig,
) -> Result<(), DaemonError> {
    serve_with_limits(
        listener,
        config,
        tick,
        sync_tick,
        ConnectionLimits::default(),
    )
}

/// Bounds on one client connection. The accept loop serves connections one at a time, so a peer
/// that connects and stays silent, trickles bytes, or never reads its reply would otherwise stall
/// every other session. The timeout is one TOTAL deadline per direction, kept below the CLI's 5 s
/// request timeout; both defaults are far above any real hook round-trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimits {
    /// Total time allowed to read one request and, separately, to write its reply.
    pub io_timeout: std::time::Duration,
    /// The largest request line accepted; longer input is refused as malformed.
    pub max_request_bytes: u64,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            io_timeout: std::time::Duration::from_secs(4),
            max_request_bytes: 4 * 1024 * 1024,
        }
    }
}

/// [`serve_with_ticks`] with explicit [`ConnectionLimits`] (tests inject short values).
pub fn serve_with_limits(
    listener: UnixListener,
    config: &DaemonConfig,
    tick: crate::enterprise_tick::TickConfig,
    sync_tick: crate::sync_tick::SyncTickConfig,
    limits: ConnectionLimits,
) -> Result<(), DaemonError> {
    let mut ledger = LedgerStore::open(&config.ledger_path)?;
    let mut current_task: Option<TaskSummary> = None;

    reconcile_stale_reservations(&mut ledger, config);

    // ADR-0027: before the socket accepts, a `pending` enterprise op becomes
    // `in_doubt` (its local hold released) and one bounded drain runs.
    for note in crate::enterprise_budget::startup(&mut ledger, &config.shared_budget) {
        log::append_line(&config.log_path, &note);
    }

    // Started AFTER reconciliation so the gateway's first request sees a
    // budget from which crashed predecessors' capacity has already been
    // reclaimed. The handle is kept alive for the life of `serve`; when
    // it drops, the gateway's shutdown channel closes and its thread
    // winds down.
    // `let _gateway = ...`, NOT `let _ = ...`: an underscore-prefixed
    // binding holds the value for the scope, while a bare `_` pattern
    // drops it immediately — which would close the shutdown channel and
    // stop the gateway the instant it started.
    let _gateway = begin_gateway(&mut ledger, config);
    // Same `let _x = ...` (not `let _ = ...`) discipline as `_gateway`
    // above, for the same reason: an underscore-prefixed binding holds
    // the dispatcher's shutdown channel open for the scope, while a bare
    // `_` pattern would drop it immediately and stop the dispatcher the
    // instant it started.
    let _extension_dispatcher = start_extensions(config);
    // Same `let _x` discipline: dropping the handle stops the tick.
    let _enterprise_tick = crate::enterprise_tick::start(&listener, config, tick);
    // Opt-in metadata sync delivery (ADR-0028 D6): a no-op thread unless the
    // operator enrolled and approved. Same `let _x` discipline.
    let _sync_tick = crate::sync_tick::start(config, sync_tick);

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(stream) => stream,
            Err(e) => {
                log::append_line(&config.log_path, &format!("accept error: {e}"));
                continue;
            }
        };
        match handle_connection_with_limits(stream, &mut ledger, &mut current_task, config, limits)
        {
            Ok(should_shut_down) if should_shut_down => {
                log::append_line(
                    &config.log_path,
                    "shutting down: a client speaking a newer protocol version connected \
                     (this binary was upgraded while this daemon was still running) -- the \
                     next hook invocation's ensure_daemon_connection will spawn a fresh, \
                     up-to-date daemon against the same socket path",
                );
                break;
            }
            Ok(_) => {}
            Err(e) => {
                log::append_line(&config.log_path, &format!("connection error: {e}"));
            }
        }
    }
    Ok(())
}

/// Handles exactly one request/response exchange on an already-accepted
/// connection: read, dispatch, write, close. `pub` (rather than crate-
/// private) so integration tests can drive the real dispatch logic
/// against a hand-rolled single-connection server without duplicating
/// it — see `crates/daemon/tests/preflight_integration.rs`.
///
/// Returns `Ok(true)` exactly once: when the connecting client speaks a
/// *newer* protocol version than this daemon does. That can only happen
/// because this binary was upgraded while an old daemon process was
/// still running against the same socket (HORO-1169 dogfood finding —
/// v0.0.1 -> v0.0.2 with no daemon restart in between). Rather than
/// leaving that stale daemon serving `Error` responses forever (every
/// hook call fails open with "proceeding without governance" until a
/// human notices `doctor`'s warning and manually kills it), the caller
/// (`serve`) shuts the accept loop down after this one response so the
/// *next* hook invocation's `ensure_daemon_connection` finds no live
/// daemon, and spawns a fresh, current one automatically —
/// self-healing, using the exact same spawn-on-absence path a totally
/// fresh install already relies on. A client speaking an *older*
/// protocol than this daemon is a different, ambiguous situation (which
/// binary should give way is not obvious) and is left exactly as before:
/// a returned `Error`, no shutdown.
pub fn handle_connection(
    stream: UnixStream,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<bool, DaemonError> {
    handle_connection_with_limits(
        stream,
        ledger,
        current_task,
        config,
        ConnectionLimits::default(),
    )
}

/// [`handle_connection`] with explicit [`ConnectionLimits`]: a read or write that makes no progress
/// within `io_timeout` fails that one connection, and a request line longer than
/// `max_request_bytes` is read no further and answered as malformed.
pub fn handle_connection_with_limits(
    stream: UnixStream,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
    limits: ConnectionLimits,
) -> Result<bool, DaemonError> {
    // One TOTAL deadline for reading the request: a per-call `SO_RCVTIMEO` alone would let a peer
    // that sends a byte just inside every timeout hold the serial accept loop for as long as it
    // likes (up to the size cap).
    let mut reader = BufReader::new(
        DeadlineReader {
            stream: stream.try_clone()?,
            deadline: std::time::Instant::now() + limits.io_timeout,
        }
        .take(limits.max_request_bytes),
    );
    // Read the line by hand (not `wire::read_message`) so a line that hit the cap without its
    // newline is REFUSED. Truncating at the cap and parsing what is left would accept an oversized
    // request whose first bytes happen to be valid JSON (e.g. a request padded with whitespace).
    let mut line = String::new();
    let envelope: Result<RequestEnvelope, String> = match reader.read_line(&mut line) {
        Err(e) => Err(e.to_string()),
        Ok(0) => Err("connection closed before a request line".to_string()),
        Ok(n) if n as u64 >= limits.max_request_bytes && !line.ends_with('\n') => Err(format!(
            "request exceeds {} bytes",
            limits.max_request_bytes
        )),
        Ok(_) => serde_json::from_str(line.trim_end()).map_err(|e| e.to_string()),
    };

    let mut shut_down_after_reply = false;
    let response = match envelope {
        Ok(envelope) if envelope.protocol_version != PROTOCOL_VERSION => {
            shut_down_after_reply = envelope.protocol_version > PROTOCOL_VERSION;
            Response::Error {
                message: format!(
                    "protocol version mismatch: daemon speaks {PROTOCOL_VERSION}, client sent {}",
                    envelope.protocol_version
                ),
            }
        }
        Ok(envelope) => dispatch(envelope.request, ledger, current_task, config),
        Err(e) => {
            log::append_line(&config.log_path, &format!("malformed request: {e}"));
            Response::Error {
                message: "malformed request".to_string(),
            }
        }
    };

    let out = ResponseEnvelope {
        protocol_version: PROTOCOL_VERSION,
        response,
    };
    wire::write_message(
        DeadlineWriter {
            stream: stream.try_clone()?,
            deadline: std::time::Instant::now() + limits.io_timeout,
        },
        &out,
    )?;
    Ok(shut_down_after_reply)
}

/// A peer that has already closed makes some platforms (macOS) refuse a later
/// `set_read_timeout`/`set_write_timeout` with `EINVAL`. The buffered request is still readable
/// (then EOF), so that refusal must not abort the connection: doing so would drop a
/// fire-and-forget event such as `ToolInvoked` that the client wrote just before closing.
fn tolerate_closed_peer(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(()),
        other => other,
    }
}

/// `Read` with one total deadline for the whole request (see [`handle_connection_with_limits`]).
struct DeadlineReader {
    stream: UnixStream,
    deadline: std::time::Instant,
}

impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            // `set_read_timeout(Some(ZERO))` is itself an error, so report the expiry directly.
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
        }
        tolerate_closed_peer(self.stream.set_read_timeout(Some(remaining)))?;
        self.stream.read(buf)
    }
}

/// `Write` with one total deadline for the whole reply, so a client that never reads cannot hold
/// the accept loop.
struct DeadlineWriter {
    stream: UnixStream,
    deadline: std::time::Instant,
}

impl std::io::Write for DeadlineWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
        }
        tolerate_closed_peer(self.stream.set_write_timeout(Some(remaining)))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

// `pub(crate)`, not private: trusted-principal mode's own accept loop
// (`trusted_principal::serve::serve_trusted`, behind the non-default
// `trusted-principal` feature) calls this exact function after its own
// confused-deputy sanitizer runs, rather than duplicating dispatch
// logic. This is a visibility change only — `serve` and
// `handle_connection` (and its 20 test call sites) are not touched, so
// default mode's behavior is byte-identical (PR-2's design doc §4.3).
pub(crate) fn dispatch(
    request: Request,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Response {
    // Reserved internal routing keys must not be reachable through legacy
    // native-session mutation requests.
    let legacy_session = match &request {
        Request::Preflight { session_id, .. }
        | Request::ToolInvoked { session_id, .. }
        | Request::Finalize { session_id, .. } => Some(session_id.as_str()),
        _ => None,
    };
    if legacy_session.is_some_and(|id| {
        id.starts_with("execution-owner-v1:") || crate::legacy_executor::is_reserved_session(id)
    }) {
        return Response::Error {
            message: "reserved execution owner scope requires owner protocol".to_owned(),
        };
    }
    match request {
        Request::ExecutionOwner { event } => {
            match crate::execution_owner::handle(&event, ledger, config) {
                Ok(outcome) => Response::ExecutionOwner(Box::new(outcome)),
                Err(e) => {
                    log::append_line(&config.log_path, &format!("execution owner error: {e}"));
                    Response::Error {
                        message: "execution owner storage error; retry the exact native replay key to confirm effect"
                            .to_owned(),
                    }
                }
            }
        }
        Request::Preflight {
            task_hint,
            cwd,
            session_id,
            agent_id,
            provider,
        } => match handle_preflight_for_lane(
            &task_hint,
            &cwd,
            &session_id,
            &crate::legacy_executor::lane_key(
                &session_id,
                agent_id.as_deref(),
                provider.as_deref(),
            ),
            ledger,
            config,
        ) {
            Ok(result) => {
                // A fresh preflight resolves to the SAME task on a second
                // (or later) prompt within a session (docs/adr/0002), and
                // that task's `replan_state` in the ledger may already
                // carry replans/escalation from earlier in the session.
                // Seed the displayed state from the ledger rather than
                // hardcoding `Stable` — otherwise a task that has already
                // exhausted its auto-replan budget would misleadingly
                // show "stable" again until its next material event.
                let replan_state =
                    replan_state_for_summary(ledger, result.task_id, &config.replan_hysteresis);
                *current_task = Some(TaskSummary {
                    task_id: result.task_id,
                    confidence: result.confidence,
                    recon_cost_seconds: result.recon_cost_seconds,
                    plan_id: result.plan_id,
                    remaining_estimate: result
                        .estimate
                        .clone()
                        .unwrap_or_else(Estimate::cold_start),
                    replan_state,
                });
                Response::Preflight(Box::new(result))
            }
            Err(e) => {
                log::append_line(&config.log_path, &format!("preflight error: {e}"));
                Response::Error {
                    message: "internal error handling preflight request".to_string(),
                }
            }
        },
        Request::Status => {
            // One ledger read for both budget fields (HORO-1709). Splitting
            // this into a posture read and an amounts read would let the
            // percentage and the amounts in the same reply describe
            // different instants.
            let (task_budget, task_budget_amounts, task_budget_freshness) =
                match current_task.as_ref() {
                    Some(task) => {
                        let (posture, amounts, freshness) = budget_reading(
                            ledger,
                            task.task_id,
                            config.reservation_ttl_secs,
                            time::OffsetDateTime::now_utc,
                        );
                        (Some(posture), amounts, freshness)
                    }
                    // No current task: a share of a budget that was never
                    // admitted is not zero, it is absent — and so are its
                    // amounts. What the reply still carries is
                    // `configured_budget`, which is a different scope and
                    // labelled as one.
                    None => (None, None, None),
                };
            Response::Status(Box::new(StatusResult {
                scope: libra_governor_protocol::StatusScope::HostLatestObservation,
                task_budget,
                task_budget_amounts,
                task_budget_freshness,
                configured_budget: configured_budget(config),
                current_task: current_task.clone(),
            }))
        }
        Request::ToolInvoked {
            session_id,
            tool_name,
            agent_id,
            provider,
        } => match handle_tool_invoked_for_provider_lane(
            &session_id,
            &crate::legacy_executor::lane_key(
                &session_id,
                agent_id.as_deref(),
                provider.as_deref(),
            ),
            provider.as_deref(),
            &tool_name,
            ledger,
            current_task,
            config,
        ) {
            Ok(()) => Response::Ack,
            Err(e) => {
                log::append_line(&config.log_path, &format!("tool_invoked error: {e}"));
                Response::Error {
                    message: "internal error recording tool invocation".to_string(),
                }
            }
        },
        Request::Finalize {
            session_id,
            model,
            provider,
            transcript_path,
            agent_id,
            prompt_id,
        } => match handle_finalize_for_lane(
            &session_id,
            &crate::legacy_executor::lane_key(
                &session_id,
                agent_id.as_deref(),
                provider.as_deref(),
            ),
            model,
            provider,
            transcript_path.as_deref(),
            prompt_id.as_deref(),
            ledger,
            current_task,
            config,
        ) {
            Ok(outcome) => Response::Finalize(outcome),
            Err(e) => {
                log::append_line(&config.log_path, &format!("finalize error: {e}"));
                Response::Error {
                    message: "internal error finalizing task".to_string(),
                }
            }
        },
        Request::GatewayStatus => Response::GatewayStatus(Box::new(gateway_status(config))),
        Request::Doctor => Response::Doctor(Box::new(handle_doctor(ledger, config))),
        Request::CalibrationReport => match handle_calibration_report(ledger, config) {
            Ok(result) => Response::CalibrationReport(Box::new(result)),
            Err(e) => {
                log::append_line(&config.log_path, &format!("calibration_report error: {e}"));
                Response::Error {
                    message: "internal error computing calibration report".to_string(),
                }
            }
        },
        Request::RecordOutcome {
            task_id,
            plan_id,
            source_id,
            idempotency_key,
            outcome,
            signed_claim,
        } => match handle_record_outcome(
            RecordOutcomePush {
                task_id,
                plan_id,
                source_id: &source_id,
                idempotency_key: &idempotency_key,
                outcome,
                signed_claim: signed_claim.as_ref(),
            },
            ledger,
            config,
        ) {
            Ok(result) => Response::OutcomeRecorded(result),
            Err(e) => {
                log::append_line(&config.log_path, &format!("record_outcome error: {e}"));
                Response::Error {
                    message: "internal error recording outcome".to_string(),
                }
            }
        },
        // Authoritative attestation exists only in trusted-principal mode,
        // where `serve_trusted` answers it before reaching `dispatch`
        // (ADR-0019, HORO-2904). Every default daemon, and the trusted
        // daemon's own fallthrough, refuses it and writes nothing.
        Request::AttestOutcome { .. } => Response::Error {
            message: "AttestOutcome is not available on this daemon".to_string(),
        },
        Request::Launch { launch } => {
            let now = time::OffsetDateTime::now_utc();
            let outcome = match launch {
                libra_governor_protocol::LaunchRequest::Admit {
                    pool_alias,
                    launch_id,
                } => crate::launch_gate::handle_admit(
                    ledger,
                    config.launch_gate.as_ref(),
                    &pool_alias,
                    launch_id,
                    now,
                ),
                libra_governor_protocol::LaunchRequest::Renew {
                    reservation_id,
                    launch_id,
                } => crate::launch_gate::handle_renew(
                    ledger,
                    config.launch_gate.as_ref(),
                    reservation_id,
                    launch_id,
                    now,
                ),
                libra_governor_protocol::LaunchRequest::Release {
                    reservation_id,
                    launch_id,
                } => crate::launch_gate::handle_release(ledger, reservation_id, launch_id, now),
                libra_governor_protocol::LaunchRequest::Status {} => {
                    crate::launch_gate::handle_status(ledger, config.launch_gate.as_ref(), now)
                }
            };
            match outcome {
                Ok(outcome) => Response::Launch(Box::new(outcome)),
                Err(e) => {
                    log::append_line(&config.log_path, &format!("launch gate error: {e}"));
                    Response::Error {
                        message: "internal error handling launch gate request".to_string(),
                    }
                }
            }
        }
        Request::MeteredPool { metered_pool } => {
            let now = time::OffsetDateTime::now_utc();
            let outcome = match metered_pool {
                libra_governor_protocol::MeteredPoolRequest::Reserve {
                    owner,
                    alias,
                    unit,
                    amount,
                    session_id,
                    idempotency_key,
                    session_cap,
                } => crate::metered_pool::handle_reserve(
                    ledger,
                    crate::metered_pool::MeteredReserveArgs {
                        owner: &owner,
                        alias: &alias,
                        unit,
                        amount,
                        session_id: &session_id,
                        idempotency_key: &idempotency_key,
                        session_cap,
                    },
                    now,
                ),
                libra_governor_protocol::MeteredPoolRequest::Settle {
                    reservation_id,
                    owner,
                    session_id,
                    actual,
                } => crate::metered_pool::handle_settle(
                    ledger,
                    reservation_id,
                    &owner,
                    &session_id,
                    actual,
                    now,
                ),
                libra_governor_protocol::MeteredPoolRequest::Release {
                    reservation_id,
                    owner,
                    session_id,
                } => crate::metered_pool::handle_release(
                    ledger,
                    reservation_id,
                    &owner,
                    &session_id,
                    now,
                ),
                libra_governor_protocol::MeteredPoolRequest::Status { owner, alias } => {
                    crate::metered_pool::handle_status(ledger, &owner, &alias, now)
                }
            };
            match outcome {
                Ok(outcome) => Response::MeteredPool(Box::new(outcome)),
                Err(e) => {
                    log::append_line(&config.log_path, &format!("metered pool error: {e}"));
                    Response::Error {
                        message: "internal error handling metered pool request".to_string(),
                    }
                }
            }
        }
        Request::SharedBudget { shared_budget } => {
            use libra_governor_protocol::{SharedBudgetOutcome, SharedBudgetRequest};
            let rt = &config.shared_budget;
            // A request that finishes work (settle, charge, tail) is followed
            // by one bounded reconciler call. Admit makes at most one
            // connector call of its own, so it is never followed by one.
            let reconcile_after = !matches!(
                shared_budget,
                SharedBudgetRequest::Admit { .. }
                    | SharedBudgetRequest::Check { .. }
                    | SharedBudgetRequest::Status {}
                    | SharedBudgetRequest::Reconcile { .. }
            );
            let outcome = match shared_budget {
                SharedBudgetRequest::Admit {
                    session_id,
                    agent_id,
                    prompt_id,
                    provider,
                } => crate::shared_budget::admit(
                    ledger,
                    rt,
                    &session_id,
                    agent_id.as_deref(),
                    prompt_id.as_deref(),
                    provider.as_deref(),
                ),
                SharedBudgetRequest::Check {
                    session_id,
                    agent_id,
                    provider,
                } => crate::shared_budget::check(
                    ledger,
                    rt,
                    &session_id,
                    agent_id.as_deref(),
                    provider.as_deref(),
                ),
                SharedBudgetRequest::ChargeAgent {
                    session_id,
                    agent_id,
                    amount_usd_cents,
                    idempotency_key,
                    charge_source,
                    event_time,
                    provider,
                } => crate::shared_budget::charge(
                    ledger,
                    rt,
                    &session_id,
                    agent_id.as_deref(),
                    amount_usd_cents,
                    &idempotency_key,
                    charge_source,
                    event_time.as_deref(),
                    provider.as_deref(),
                ),
                SharedBudgetRequest::ChargeAgentTranscript {
                    session_id,
                    agent_id,
                    agent_transcript_path,
                } => {
                    let outcome = crate::shared_budget::charge_agent_transcript(
                        ledger,
                        rt,
                        &session_id,
                        agent_id.as_deref(),
                        &agent_transcript_path,
                    );
                    if let Ok(o) = &outcome {
                        if let Some(line) =
                            crate::shared_budget::transcript_charge_log(&session_id, o)
                        {
                            log::append_line(&config.log_path, &line);
                        }
                    }
                    outcome
                }
                SharedBudgetRequest::SettleTail {
                    session_id,
                    transcript_path,
                    provider,
                } => {
                    let outcome = crate::shared_budget::settle_tail(
                        ledger,
                        rt,
                        &session_id,
                        &transcript_path,
                        provider.as_deref(),
                    );
                    if let Ok(o) = &outcome {
                        log::append_line(
                            &config.log_path,
                            &crate::shared_budget::tail_log(&session_id, o),
                        );
                    }
                    outcome
                }
                SharedBudgetRequest::TranscriptReady {
                    session_id,
                    transcript_path,
                    provider,
                } => crate::shared_budget::transcript_ready(
                    ledger,
                    rt,
                    &session_id,
                    &transcript_path,
                    provider.as_deref(),
                ),
                SharedBudgetRequest::SettleTurn {
                    session_id,
                    turn_id,
                    model,
                    transcript_path,
                } => crate::shared_budget::settle_codex_request(
                    ledger,
                    rt,
                    &session_id,
                    &turn_id,
                    model.as_deref(),
                    transcript_path.as_deref(),
                )
                .map(|(outcome, label)| {
                    if let Some(label) = label {
                        log::append_line(&config.log_path, &label);
                    }
                    outcome
                }),
                SharedBudgetRequest::Reconcile { max_calls, wall_ms } => {
                    let calls = max_calls.map_or(crate::enterprise_budget::PASS_CALLS, |n| {
                        usize::try_from(n)
                            .unwrap_or(usize::MAX)
                            .clamp(1, crate::enterprise_budget::PASS_CALLS)
                    });
                    let wall = wall_ms.map(|ms| std::time::Duration::from_millis(ms.min(30_000)));
                    crate::enterprise_budget::reconcile_pass_within(ledger, rt, calls, wall).map(
                        |pass| match pass {
                            Some(pass) => SharedBudgetOutcome::Reconciled(Box::new(
                                crate::enterprise_budget::wire_report(&pass),
                            )),
                            None => SharedBudgetOutcome::NotConfigured,
                        },
                    )
                }
                SharedBudgetRequest::Status {} => {
                    let gateway = config.gateway_stats.snapshot();
                    crate::shared_budget::status_with_gateway(
                        ledger,
                        rt,
                        crate::shared_budget::GatewayCounters {
                            truncated_settles: gateway.truncated_settles,
                            input_bound_violations: gateway.input_bound_violations,
                        },
                    )
                    .map(|status| SharedBudgetOutcome::Status(Box::new(status)))
                }
            };
            if reconcile_after {
                if let Err(e) = crate::enterprise_budget::reconcile(ledger, rt, 1) {
                    log::append_line(
                        &config.log_path,
                        &format!("enterprise reconcile error: {e}"),
                    );
                }
            }
            match outcome {
                Ok(outcome) => Response::SharedBudget(Box::new(outcome)),
                Err(e) => {
                    log::append_line(&config.log_path, &format!("shared budget error: {e}"));
                    Response::Error {
                        message: "internal error handling shared budget request".to_string(),
                    }
                }
            }
        }
    }
}

/// The default [`AdmissionPolicy`]s `calibration report` replays against
/// local history — a short, medium wall-clock deadline at the same
/// threshold quantile (P80) the estimator itself would be checked
/// against for an admission decision. Not tunable yet (no `Request`
/// field for it): a fixed, documented default is more useful for a
/// pre-launch product's first real evidence than a configuration surface
/// nobody has asked for.
const DEFAULT_ADMISSION_POLICIES: [AdmissionPolicy; 2] = [
    AdmissionPolicy {
        deadline_secs: 300,
        threshold_quantile: 0.80,
    },
    AdmissionPolicy {
        deadline_secs: 600,
        threshold_quantile: 0.80,
    },
];

/// Computes real duration-coverage and admission-replay calibration
/// metrics (HORO-1132) over every locally recorded receipt paired back to
/// its originating estimate. Per this repo's own architecture rule (see
/// `ARCHITECTURE.md`), this computation lives in the daemon, not the CLI
/// reaching into the ledger directly.
fn handle_calibration_report(
    ledger: &LedgerStore,
    config: &DaemonConfig,
) -> Result<CalibrationReportResult, DaemonError> {
    let (pairs, dropped_rows) = ledger.calibration_pairs()?;
    if dropped_rows > 0 {
        log::append_line(
            &config.log_path,
            &format!(
                "calibration_report: dropped {dropped_rows} receipt row(s) with no usable \
                 estimate (estimate-less plan or cold-start estimate)"
            ),
        );
    }

    let coverage = duration_coverage(&pairs);
    let admission = DEFAULT_ADMISSION_POLICIES
        .into_iter()
        .map(|policy| AdmissionPolicyReport {
            policy,
            outcome: admission_replay(&pairs, policy),
        })
        .collect();

    let active_regime = current_regime(config, libra_governor_domain::FEATURE_SCHEMA_VERSION);
    let regime = build_report(
        &pairs,
        &active_regime.key,
        libra_governor_domain::BucketTier::Global,
    );

    Ok(CalibrationReportResult {
        coverage,
        admission,
        dropped_rows,
        regime,
    })
}

/// Maps `task_id`'s persisted [`libra_governor_domain::ReplanHysteresisState`]
/// onto the statusline-facing [`ReplanState`] (HORO-1139): a task that has
/// already reached `max_auto_replans` displays as escalated, one with a
/// nonzero `auto_replan_count` displays its count, otherwise `Stable`.
/// Used both by the `Preflight` dispatch arm (so a second prompt in the
/// same session shows a task's real replan history, not a hardcoded
/// `Stable`) and available for any future caller building a `TaskSummary`
/// from scratch. A lookup failure degrades to `Stable` rather than
/// failing the whole preflight over what is purely a display concern.
fn replan_state_for_summary(
    ledger: &LedgerStore,
    task_id: libra_governor_domain::TaskId,
    hysteresis_config: &libra_governor_domain::ReplanHysteresisConfig,
) -> ReplanState {
    let state = match ledger.replan_state_for_task(task_id) {
        Ok(state) => state,
        Err(_) => return ReplanState::Stable,
    };
    if state.auto_replan_count >= hysteresis_config.max_auto_replans {
        ReplanState::EscalatedAwaitingApproval
    } else if state.auto_replan_count > 0 {
        ReplanState::Replanned {
            count: state.auto_replan_count,
        }
    } else {
        ReplanState::Stable
    }
}

/// What the reservation ledger says about `task_id`'s envelope right now
/// (HORO-1634), for the `Status` reply: the classification and the amounts
/// it classifies, together.
///
/// # One read, not four (HORO-1709)
///
/// This function used to make four reads — `available` for the headroom,
/// `reservations_for_task` for whether anything had ever been committed,
/// `task_budget` for the ceiling — and the doc here used to defend that,
/// on the ground that a new `LedgerStore` method to collapse them would
/// be a worse trade than one extra indexed primary-key lookup. That was
/// a reasonable call while the reply carried a single percentage. It
/// stops being one the moment the reply carries amounts as well.
///
/// Amounts and a percentage are two claims a reader will check against
/// each other, and separate reads cannot keep them consistent: a
/// settlement committing between the ceiling read and the sum read
/// yields a correct ceiling, correct sums, and a line that does not add
/// up. The cost of the extra lookups was never the real argument; the
/// snapshot's value is that every figure is a projection of **one**
/// observation. So `LedgerStore::budget_snapshot` reads all of it inside
/// one transaction and [`BudgetPosture::from_snapshot`] classifies the
/// result — which also puts the branch order, the HORO-1708 observation
/// check and the exhaustion rule in one testable place instead of in a
/// daemon handler.
///
/// No extra *round trip* either way, which remains the cost that matters:
/// the figure is computed while answering a request the statusline
/// provider was already going to make, the only way a budget reading is
/// affordable inside a 200 ms hot-path probe.
///
/// # What the figures include
///
/// The whole envelope — `hard_limit - settled - active`, with the
/// protected Completion Reserve left in it. The reserve is earmarked, not
/// spent, and required completion work may still draw against it, so
/// subtracting it here would report less room than the task has. This is
/// the `RequiredWork` view, and the ledger's own test pins it against
/// `available(task, RequiredWork)`. The gateway's authority check
/// (`gateway_authority::authorize`) takes the narrower `OptionalWork`
/// view for the opposite and correct reason — it cannot tell whether an
/// HTTP request is required work, so it takes the weaker claim. Two
/// different questions, not a disagreement.
///
/// A ledger error becomes [`BudgetPosture::Unreadable`] with no amounts
/// rather than failing the whole `Status`: a budget that could not be
/// read must not cost the user the task state that could.
///
/// # Freshness (HORO-1904)
///
/// Also reports whether the envelope's own last-write instant is recent
/// enough to trust, via `libra_governor_domain::ledger_freshness` —
/// observational only, and entirely independent of this function's
/// posture classification above: a `Stale` reading never changes
/// `BudgetPosture`, `BudgetSnapshot`, or anything else about what gets
/// reported, only whether the caller is told to trust it.
///
/// `now` is a closure rather than a plain `OffsetDateTime` so the caller
/// can defer sampling the clock until after the ledger read returns —
/// see the call site's own comment on why that ordering matters under
/// this ledger's one-connection-per-`LedgerStore` design.
fn budget_reading(
    ledger: &LedgerStore,
    task_id: libra_governor_domain::TaskId,
    max_staleness_secs: u64,
    now: impl FnOnce() -> time::OffsetDateTime,
) -> (
    BudgetPosture,
    Option<BudgetSnapshot>,
    Option<libra_governor_domain::LedgerFreshness>,
) {
    match ledger.budget_snapshot_with_last_touch(task_id) {
        Ok(Some((snapshot, last_touched_at))) => {
            let freshness =
                libra_governor_domain::ledger_freshness(last_touched_at, now(), max_staleness_secs);
            (
                BudgetPosture::from_snapshot(&snapshot),
                Some(snapshot),
                Some(freshness),
            )
        }
        // No budget row: there is no envelope to report amounts of, so
        // the amounts are absent rather than zero — and there is nothing
        // to report freshness of either.
        Ok(None) => (BudgetPosture::NotEstablished, None, None),
        Err(_) => (BudgetPosture::Unreadable, None, None),
    }
}

/// The ceiling the running policy would give the *next* task admitted
/// here (HORO-1709) — scope [`libra_governor_protocol::BudgetScope::ConfiguredDefault`].
///
/// Read from the policy the daemon is actually running, not from
/// `config.json` on disk, because the running value is the one that will
/// be copied into the next task's budget row. A config edited since
/// startup is reported by `doctor`'s `running_config_matches_disk` and by
/// the statusline's `profile` segment; it is not this function's job to
/// pre-empt either with a figure that is not in force.
///
/// Always `Some` — a daemon cannot run without a resolved policy — but
/// returned as an `Option` because the protocol field is one, and because
/// a future policy shape with no resource bound should degrade to "not
/// reported" rather than to a fabricated ceiling.
fn configured_budget(config: &DaemonConfig) -> Option<ConfiguredBudget> {
    // A turn-scoped daemon (HORO-1727 S5) configures no lifetime cap for a
    // new task: reporting the stored 150,000 would state a limit admission
    // does not enforce. The scope only takes effect with a turn bound, the
    // same rule the ledger gate applies, so the two cannot disagree.
    let turn_scoped = config.lifetime_scope == libra_governor_domain::LifetimeScope::TurnScoped
        && config.policy.turn.is_some();
    Some(if turn_scoped {
        ConfiguredBudget {
            ceiling: None,
            turn_ceiling: config.policy.turn.as_ref().map(|turn| turn.ceiling),
        }
    } else {
        ConfiguredBudget {
            ceiling: Some(config.policy.resource.hard_ceiling),
            turn_ceiling: None,
        }
    })
}

/// Builds the execution regime the daemon can honestly observe right
/// now (HORO-1671). `model`/`harness`/`harness_version`/`effort` are
/// genuinely latent today — no hook payload exposes them at preflight,
/// and `ExecutionReceipt::provider` is always `None` at finalize (see
/// `libra_governor_domain::execution_receipt` docs) — so this never
/// fakes a value for them; `RegimeKeyBuilder::build` leaves them
/// `Unavailable` by default. `pricing_version`/`enforcement_tier` are
/// real facts of the daemon's own gateway configuration when one is
/// configured, `Unavailable { NoGatewayConfigured }` otherwise — never
/// the bare build-time pricing constant asserted against nothing.
fn current_regime(config: &DaemonConfig, feature_schema_version: &str) -> RegimeProvenance {
    let key = match &config.gateway {
        Some(gateway) => RegimeKey::builder()
            .gateway_pricing(Some(libra_governor_gateway::pricing::PRICING_VERSION))
            .enforcement_tier(Some(gateway.credential_mode.tier()))
            .feature_schema(feature_schema_version)
            .build(),
        None => RegimeKey::builder()
            .feature_schema(feature_schema_version)
            .build(),
    };
    // Per-task cache-class/topology facts require a real gateway-request
    // aggregate query this ticket does not build (see ADR 0010) —
    // reported as "no cache observed" rather than guessed.
    RegimeProvenance::new(key, None, CacheClass::NoCacheObserved)
}

#[cfg(test)]
fn handle_preflight(
    task_hint: &str,
    cwd: &std::path::Path,
    session_id: &str,
    ledger: &mut LedgerStore,
    config: &DaemonConfig,
) -> Result<PreflightResult, DaemonError> {
    handle_preflight_for_lane(task_hint, cwd, session_id, session_id, ledger, config)
}

/// `session_id` is the host's own session (what extensions are told);
/// `lane` is the ledger key the task, plan and reservation bind to -- the
/// session itself for its main executor, a derived key for a subagent (see
/// [`crate::legacy_executor`]).
fn handle_preflight_for_lane(
    task_hint: &str,
    cwd: &std::path::Path,
    session_id: &str,
    lane: &str,
    ledger: &mut LedgerStore,
    config: &DaemonConfig,
) -> Result<PreflightResult, DaemonError> {
    reconcile_stale_reservations(ledger, config);
    let recon = recon::run_recon(cwd, task_hint, &config.recon_budget);
    handle_preflight_prepared_for_lane(task_hint, cwd, session_id, lane, recon, ledger, config)
}

pub(crate) fn handle_preflight_prepared(
    task_hint: &str,
    cwd: &std::path::Path,
    session_id: &str,
    recon: recon::ReconOutput,
    ledger: &mut LedgerStore,
    config: &DaemonConfig,
) -> Result<PreflightResult, DaemonError> {
    handle_preflight_prepared_for_lane(
        task_hint, cwd, session_id, session_id, recon, ledger, config,
    )
}

fn handle_preflight_prepared_for_lane(
    task_hint: &str,
    cwd: &std::path::Path,
    session_id: &str,
    lane: &str,
    recon: recon::ReconOutput,
    ledger: &mut LedgerStore,
    config: &DaemonConfig,
) -> Result<PreflightResult, DaemonError> {
    let now = time::OffsetDateTime::now_utc();

    let task_id = ledger.resolve_or_create_task_for_session(lane, now)?;
    // A fresh Preflight starts a turn: its tool calls are counted from zero (and the replan
    // baseline with them), so the turn's receipt is that turn's own count. A mid-turn replan
    // does not come through here, so counts keep accumulating within a turn.
    ledger.reset_turn_tool_calls(lane, task_id)?;
    let previous_contract = ledger.latest_contract(task_id)?;
    let had_existing_budget = ledger.task_budget(task_id)?.is_some();
    // Captured before `supersede_in_flight_preflights` below so the
    // outgoing plan's reservation (if this is a second-or-later prompt
    // in the same session, not a replan) can be released rather than
    // left `active` and untouched until its TTL eventually expires
    // (HORO-1141).
    let previous_plan_id = ledger.in_flight_plan_for_session(lane)?;

    let contract = contract::draft_contract(previous_contract.as_ref(), &recon);
    ledger.insert_contract(task_id, &contract, now)?;

    // Estimator input (HORO-1130): real task-class bucketing over
    // preflight-knowable features. `model` is unavailable at preflight
    // time (see `features::derive_task_features` docs) so it is always
    // `None` here — the RepoTopologyModel tier of the ladder simply never
    // matches on it until a future preflight payload exposes the model
    // up front.
    let task_features = features::derive_task_features(&recon, task_hint, cwd, None);
    let history = ledger.receipts_for_estimation(&task_features.repo_key)?;
    let regime = current_regime(config, &task_features.feature_schema_version);
    let estimate = libra_governor_estimator::estimate_bucketed(&history, &task_features, &regime);

    let plan = libra_governor_domain::ExecutionPlan::new(task_id, contract.revision, None, now)
        .with_estimate(estimate.clone())
        .with_task_features(Some(task_features));
    ledger.insert_plan(&plan)?;

    // Supersede any prior in-flight preflight for this session before
    // recording the new one, so at most one is ever in_flight at a time
    // — this is what keeps a re-invoked hook (new prompt, or a user
    // cancelling mid-session) from leaving orphaned "active" state.
    ledger.supersede_in_flight_preflights(lane)?;
    ledger.record_preflight(lane, task_id, plan.id, now)?;

    // Release the outgoing plan's reservation, if any (HORO-1141): a
    // fresh (non-replan) preflight for a task that already had an
    // in-flight plan — e.g. a second prompt in the same session — must
    // not leave that plan's envelope `active` forever; only `ToolInvoked`'s
    // replan path and `Finalize`'s settlement otherwise touch it.
    if let Some(previous_plan_id) = previous_plan_id {
        ledger.release_active_for_plan(task_id, previous_plan_id, now)?;
    }

    // Business Context Provider fetch (HORO-1174). Deliberately BEFORE
    // the Completion Reserve/budget block below: `initialize_task_budget`/
    // `adjust_completion_reserve` must always use `config.policy` (the
    // durable, unnarrowed policy) — never `effective_policy` — so the
    // ordering here is not load-bearing, but placing the fetch first
    // keeps every use of `effective_policy` textually after the one
    // place it is computed. On any failure (not configured, fetch error,
    // malformed/oversized/wrong-schema-version response, or a deadline
    // that fails to narrow validly) this fails open: `effective_policy`
    // stays `config.policy.clone()` and `business_context_summary` stays
    // `None`.
    let extension_rt = extension_runtime(config);
    let mut effective_policy = config.policy.clone();
    let mut business_context_summary: Option<BusinessContextSummary> = None;
    if let (Some(surface), Some(client)) = (
        &extension_rt.business_context_provider,
        &extension_rt.client,
    ) {
        let repo_key = features::repo_key(cwd);
        let request = BusinessContextRequest::new(
            uuid::Uuid::new_v4().to_string(),
            task_id,
            session_id.to_string(),
            repo_key,
            cwd.to_path_buf(),
            now,
        );
        match client.fetch_business_context(surface, &request) {
            Ok(response) => {
                let advisory_criteria: Vec<String> = response
                    .advisory_criteria
                    .into_iter()
                    .take(MAX_ADVISORY_CRITERIA)
                    .map(|s| {
                        libra_governor_extension::truncate_chars(&s, MAX_ADVISORY_CRITERION_CHARS)
                    })
                    .collect();
                let (narrowed, applied) =
                    apply_business_context(&config.policy, response.deadline, now);
                if response.deadline.is_some() && !applied {
                    log::append_line(
                        &config.log_path,
                        &format!(
                            "task {task_id}: business context deadline could not be applied \
                             (past deadline or failed validation) — using the unnarrowed policy"
                        ),
                    );
                }
                effective_policy = narrowed;
                let summary = BusinessContextSummary {
                    provider_id: response.provider_id,
                    schema_version: response.schema_version,
                    priority: response.priority,
                    cost_center: response.cost_center,
                    deadline: response.deadline,
                    advisory_criteria,
                    external_refs: response.external_refs,
                    applied,
                    received_at: now,
                };
                let priority_str = summary.priority.map(priority_to_str);
                let advisory_json = serde_json::to_string(&summary.advisory_criteria).ok();
                let refs_json = serde_json::to_string(&summary.external_refs).ok();
                if let Err(e) = ledger.insert_business_context(BusinessContextInsert {
                    id: &uuid::Uuid::new_v4().to_string(),
                    task_id,
                    plan_id: Some(plan.id),
                    provider_id: &summary.provider_id,
                    schema_version: &summary.schema_version,
                    priority: priority_str,
                    deadline: summary.deadline,
                    cost_center: summary.cost_center.as_deref(),
                    advisory_criteria_json: advisory_json.as_deref(),
                    external_refs_json: refs_json.as_deref(),
                    applied: summary.applied,
                    received_at: summary.received_at,
                }) {
                    log::append_line(
                        &config.log_path,
                        &format!("task {task_id}: could not persist business context row: {e}"),
                    );
                }
                business_context_summary = Some(summary);
            }
            Err(e) => {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: business context fetch failed (fail-open, unnarrowed \
                         policy) — {e}"
                    ),
                );
            }
        }
    }

    // Completion Reserve + atomic admission (HORO-1141): the first real
    // wiring of HORO-1137's `Policy::evaluate` into the daemon. Every
    // task's budget is initialized (idempotently — a no-op if one
    // already exists) from `config.policy` and the reserve this
    // contract/estimate imply; a second-or-later preflight for the same
    // task (a new prompt in the same session, or a replan) recomputes
    // and adjusts the reserve against the freshest evidence.
    let reserve_estimate = completion_reserve_for(&contract, Some(&estimate), &config.policy);
    let budget = ledger.initialize_task_budget_scoped(
        task_id,
        &config.policy,
        &reserve_estimate,
        config.lifetime_scope,
        now,
    )?;
    if had_existing_budget {
        match ledger.adjust_completion_reserve(
            task_id,
            reserve_estimate.amount,
            reserve_estimate.basis,
            now,
        )? {
            libra_governor_ledger::AdjustOutcome::Insufficient { available, .. } => {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: could not raise completion reserve to \
                         {reserve_estimate:?} — only {available:?} of headroom available"
                    ),
                );
            }
            libra_governor_ledger::AdjustOutcome::Adjusted { .. }
            | libra_governor_ledger::AdjustOutcome::NoBudget => {}
        }
    }

    // Project total committed capacity (settled + active + this
    // preflight's own requested envelope) and evaluate it against the
    // policy's Hard/Elastic/Approval resource and time constraints
    // (HORO-1137). `resource_p80` is preferred when its kind matches the
    // policy's; a cold-start (or kind-mismatched) estimate falls back to
    // the policy's own target — the same basis rule `completion_reserve_for`
    // uses, applied here to the admission projection.
    let requested = estimate
        .resource_p80
        .filter(|amount| amount.kind() == budget.resource_kind)
        .unwrap_or(config.policy.turn_fallback_request());
    // `committed` is read directly from the budget snapshot's own
    // `used()`/`reserved()` (HORO-1727), never derived by subtracting
    // `available`'s headroom from a ceiling — a formula that silently
    // erodes by exactly the granted amount once `available` starts
    // counting granted renewal capacity, because the ceiling it would
    // subtract from no longer matches the one `available` computed
    // against. `RequiredWork`'s own committed figure never includes the
    // protected Completion Reserve (see `LedgerStore::available`'s doc
    // comment on the `RequiredWork` formula), matching this call site's
    // pre-HORO-1727 behavior exactly whenever `granted` is zero — which
    // is every task today.
    let snapshot = ledger.budget_snapshot(task_id)?.ok_or_else(|| {
        DaemonError::Ledger(libra_governor_ledger::LedgerError::TaskNotFound(
            task_id.to_string(),
        ))
    })?;
    let committed = snapshot.used().as_f64() + snapshot.reserved().as_f64();
    let granted = snapshot.granted();
    let projected =
        ResourceAmount::from_kind_f64(budget.resource_kind, committed + requested.as_f64());
    let projected_duration_secs = estimate.duration_p80_secs.unwrap_or(0);
    // `effective_policy`, not `config.policy` — the one deliberate lever
    // business context has on admission (HORO-1174): deadline narrowing
    // only. `initialize_task_budget_scoped`/`adjust_completion_reserve` above
    // still used `config.policy` unconditionally.
    //
    // The resource bound evaluated against is `effective_policy.resource`
    // shifted by `granted` (HORO-1727) — target, elastic ceiling, AND
    // hard ceiling, never just the hard ceiling (see
    // `ResourceBound::extended_by`'s own docs for why). This is a local
    // copy used only for this `evaluate` call: `effective_policy` itself
    // is left untouched, since it is recorded as "the policy in force"
    // further down (`enqueue_admission_and_approval_events`) and
    // `extended_by(0)` is a no-op in any case for every task today.
    let mut admission_policy = effective_policy.clone();
    admission_policy.resource = admission_policy.resource.extended_by(granted);
    // Honor the scope persisted with the task, not the daemon's current
    // configuration: a turn-scoped task is not evaluated against the
    // lifetime resource bound, and `evaluate_turn` below is its resource
    // bound (HORO-1727 S4).
    let mut decision = if budget.lifetime_scope == libra_governor_domain::LifetimeScope::TurnScoped
    {
        admission_policy.evaluate_without_lifetime_resource(
            projected,
            projected_duration_secs,
            estimate.confidence,
        )?
    } else {
        admission_policy.evaluate(projected, projected_duration_secs, estimate.confidence)?
    };

    // Turn-scoped ceiling (HORO-1727 Decision B): a second, independent
    // gate checked against THIS turn's own projected request (`requested`
    // — never `projected`, which adds committed lifetime spend on top).
    // Folded in immediately, before the Policy Webhook below, so a turn
    // Deny issues zero webhook calls and can never be overridden by an
    // external Approve — see `PolicyDecision::with_turn_outcome` docs.
    let turn_outcome = admission_policy.evaluate_turn(requested)?;
    decision = decision.with_turn_outcome(turn_outcome);

    // Policy Webhook (HORO-1174): only ever called when the projected
    // admission is ApprovalRequired — a hard-ceiling Deny issues ZERO
    // webhook requests, and a clean Admit never asks. Fail-open on any
    // failure: admission stays ApprovalRequired, matching the pre-ticket
    // behavior.
    let mut external_approval_ref: Option<ExternalApprovalEventRef> = None;
    if let Admission::ApprovalRequired(ref approval_requests) = decision.admission {
        if let (Some(surface), Some(client)) = (&extension_rt.policy_webhook, &extension_rt.client)
        {
            let webhook_request = PolicyWebhookRequest::new(
                uuid::Uuid::new_v4().to_string(),
                task_id,
                plan.id,
                session_id.to_string(),
                effective_policy.name.clone(),
                effective_policy.policy_schema_version.clone(),
                approval_requests.clone(),
                projected,
                projected_duration_secs,
                estimate.confidence,
                now,
            );
            match client.request_policy_decision(surface, &webhook_request) {
                Ok(response) => {
                    let verdict = match response.verdict {
                        WireVerdict::Approve => ExternalVerdict::Approve,
                        WireVerdict::Reject => ExternalVerdict::Reject {
                            reason: libra_governor_extension::truncate_chars(
                                response.reason.as_deref().unwrap_or(""),
                                MAX_ADVISORY_CRITERION_CHARS,
                            ),
                        },
                        WireVerdict::Abstain => ExternalVerdict::Abstain,
                    };
                    external_approval_ref = Some(ExternalApprovalEventRef {
                        provider_id: response.provider_id.clone(),
                        verdict: verdict_to_str(&verdict).to_string(),
                    });
                    let approval = ExternalApproval {
                        provider_id: response.provider_id,
                        verdict,
                        decided_at: now,
                    };
                    decision = apply_external_approval(decision, &approval);
                }
                Err(e) => {
                    log::append_line(
                        &config.log_path,
                        &format!(
                            "task {task_id}: policy webhook call failed (fail-open, admission \
                             stays ApprovalRequired) — {e}"
                        ),
                    );
                }
            }
        }
    }

    // Persist the verdict onto the plan (HORO-1146): a later
    // material-event replan needs to be able to look up whether this
    // plan was ever actually admitted before it reserves capacity on the
    // plan's behalf — see `handle_tool_invoked`.
    ledger.set_plan_admission(plan.id, &decision.admission)?;

    match &decision.admission {
        Admission::Admit => {
            // The reserve's own share of `requested` is already held on
            // `task_budgets.completion_reserve` — only the remainder
            // (the ordinary work envelope) needs an explicit reservation
            // row, so `work_envelope + completion_reserve == requested`
            // and nothing is double-counted.
            let work_envelope_value =
                (requested.as_f64() - reserve_estimate.amount.as_f64()).max(0.0);
            let work_envelope =
                ResourceAmount::from_kind_f64(budget.resource_kind, work_envelope_value);
            // When the gateway is enabled, per-request gateway
            // reservations REPLACE this plan-level envelope rather than
            // stacking with it (HORO-1144, ADR 0003 §4). Reserving both
            // would double-count the same spend against one `hard_limit`
            // and deny the task at roughly half its real budget.
            if gateway_is_running(config) {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: gateway enabled — per-request reservations replace the \
                         plan-level work envelope, none reserved here"
                    ),
                );
            } else {
                match ledger.reserve(ReserveRequest {
                    task_id,
                    session_id: lane,
                    plan_id: Some(plan.id),
                    class: ReservationClass::RequiredWork,
                    amount: work_envelope,
                    idempotency_key: &format!("plan:{}", plan.id.0),
                    now,
                    ttl_secs: config.reservation_ttl_secs,
                })? {
                    ReserveOutcome::Granted(_) | ReserveOutcome::AlreadyGranted(_) => {}
                    ReserveOutcome::Insufficient { available, .. } => {
                        log::append_line(
                            &config.log_path,
                            &format!(
                                "task {task_id}: policy admitted but the ledger could not reserve \
                             the work envelope — only {available:?} available"
                            ),
                        );
                    }
                    ReserveOutcome::NoBudget => {
                        log::append_line(
                            &config.log_path,
                            &format!("task {task_id}: reserve attempted with no task_budgets row"),
                        );
                    }
                }
            }
        }
        Admission::ApprovalRequired(_) | Admission::Deny(_) => {
            // Optional work is denied/approval-gated before it can
            // consume protected completion resources (HORO-1141
            // acceptance criterion): no reservation is written here at
            // all, so nothing beyond what earlier reservations already
            // hold is committed against this task's envelope.
            log::append_line(
                &config.log_path,
                &format!(
                    "task {task_id}: admission decision {:?} — no reservation made",
                    decision.admission
                ),
            );
        }
    }

    let completion_reserve = ledger.task_budget(task_id)?.map(|b| b.completion_reserve);

    // Event delivery (HORO-1174): enqueue `admission` (the FINAL
    // admission, post-webhook) always; enqueue `approval` only when the
    // final admission is still ApprovalRequired (a human must still
    // act). Both are inert no-ops when no `events` surface is
    // configured, or when `admission`/`approval` is not in its `kinds`
    // list — `enqueue_admission_and_approval_events` checks both.
    let business_context_ref = business_context_summary
        .as_ref()
        .map(|s| BusinessContextEventRef {
            provider_id: s.provider_id.clone(),
            applied: s.applied,
        });
    enqueue_admission_and_approval_events(
        extension_rt,
        ledger,
        task_id,
        plan.id,
        session_id,
        &decision,
        projected,
        projected_duration_secs,
        &effective_policy,
        business_context_ref,
        external_approval_ref,
        now,
        &config.log_path,
    );

    Ok(PreflightResult {
        task_id,
        contract_draft: contract,
        recon_summary: ReconSummary {
            files_scanned: recon.files_scanned,
            dirs_scanned: recon.dirs_scanned,
            likely_affected_paths: recon.likely_affected_paths,
            detected_test_commands: recon.detected_test_commands,
            truncated: recon.truncated,
            reason: recon.reason,
        },
        confidence: recon.confidence,
        recon_cost_seconds: recon.elapsed.as_secs_f64(),
        estimate: Some(estimate),
        plan_id: plan.id,
        admission: Some(decision),
        completion_reserve,
        business_context: business_context_summary,
    })
}

/// Maps a [`libra_governor_domain::Priority`] onto its lowercase wire
/// string — the same string the `business_context.priority` ledger
/// column stores.
fn priority_to_str(priority: libra_governor_domain::Priority) -> &'static str {
    match priority {
        libra_governor_domain::Priority::Low => "low",
        libra_governor_domain::Priority::Normal => "normal",
        libra_governor_domain::Priority::High => "high",
        libra_governor_domain::Priority::Urgent => "urgent",
    }
}

/// Maps an [`ExternalVerdict`] onto its closed-set wire string, for the
/// `admission`/`approval` events' `external_approval.verdict` field.
fn verdict_to_str(verdict: &ExternalVerdict) -> &'static str {
    match verdict {
        ExternalVerdict::Approve => "approve",
        ExternalVerdict::Reject { .. } => "reject",
        ExternalVerdict::Abstain => "abstain",
    }
}

/// Builds and enqueues the `admission` event (always) and the `approval`
/// event (only when `decision.admission` is still `ApprovalRequired`
/// after any Policy Webhook resolution). Errors are logged and
/// swallowed — a failure to enqueue an event must never fail the
/// preflight itself.
#[allow(clippy::too_many_arguments)]
fn enqueue_admission_and_approval_events(
    extension_rt: &ExtensionRuntime,
    ledger: &mut LedgerStore,
    task_id: TaskId,
    plan_id: PlanId,
    session_id: &str,
    decision: &libra_governor_domain::PolicyDecision,
    projected_resource: ResourceAmount,
    projected_duration_secs: u64,
    policy: &Policy,
    business_context: Option<BusinessContextEventRef>,
    external_approval: Option<ExternalApprovalEventRef>,
    now: time::OffsetDateTime,
    log_path: &std::path::Path,
) {
    let Some(events) = &extension_rt.events else {
        return;
    };

    if events.kinds.contains(&EventKind::Admission) {
        let data = AdmissionEventData {
            task_id,
            plan_id,
            session_id: session_id.to_string(),
            admission: decision.admission.clone(),
            resource_outcome: decision.resource_outcome.clone(),
            time_outcome: decision.time_outcome.clone(),
            confidence_ok: decision.confidence_ok,
            projected_resource,
            projected_duration_secs,
            policy_name: policy.name.clone(),
            policy_schema_version: policy.policy_schema_version.clone(),
            business_context: business_context.clone(),
            external_approval: external_approval.clone(),
        };
        let envelope =
            EventEnvelope::new(EventKind::Admission, env!("CARGO_PKG_VERSION"), data, now);
        if let Ok(bytes) = envelope.to_json_bytes() {
            if let Err(e) = extension_authority::enqueue_event(
                ledger,
                envelope.event_id,
                EventKind::Admission,
                &format!("plan:{}", plan_id.0),
                Some(task_id),
                &bytes,
                now,
            ) {
                log::append_line(
                    log_path,
                    &format!("task {task_id}: could not enqueue admission event: {e}"),
                );
            }
        }
    }

    if events.kinds.contains(&EventKind::Approval) {
        if let Admission::ApprovalRequired(ref approval_requests) = decision.admission {
            let data = ApprovalEventData {
                task_id,
                plan_id,
                approval_requests: approval_requests.clone(),
                external_approval,
            };
            let envelope =
                EventEnvelope::new(EventKind::Approval, env!("CARGO_PKG_VERSION"), data, now);
            if let Ok(bytes) = envelope.to_json_bytes() {
                if let Err(e) = extension_authority::enqueue_event(
                    ledger,
                    envelope.event_id,
                    EventKind::Approval,
                    &format!("plan:{}", plan_id.0),
                    Some(task_id),
                    &bytes,
                    now,
                ) {
                    log::append_line(
                        log_path,
                        &format!("task {task_id}: could not enqueue approval event: {e}"),
                    );
                }
            }
        }
    }
}

/// Handles a `ToolInvoked` notification (HORO-1139): records the tool
/// call (count + same-tool streak), then checks whether the resulting
/// evidence is a MATERIAL deviation from what the current plan's
/// estimate implied. If so, subject to hysteresis (cooldown / max
/// auto-replan count), recomputes the remaining-work estimate via the
/// deterministic tier and records a linked replan.
///
/// Deliberately does not call
/// [`libra_governor_domain::should_replan`]/[`libra_governor_domain::evaluate_replan_cost_against_policy`]
/// here: those are the general cost/benefit gate for a replan whose cost
/// is nontrivial (e.g. a future LLM-assisted tier). The deterministic
/// tier's own cost is a local SQLite re-estimate — negligible enough
/// that, once a material event clears hysteresis, it always clears
/// `should_replan` too. Both functions are still fully implemented and
/// tested at the domain level (see `crates/domain/src/replan.rs`) for a
/// caller (a future tier, or a manual replan command) whose cost is not
/// negligible.
///
/// Still fire-and-forget from the *client's* side
/// ([`crate::client::fire_and_forget`] is unaffected by anything here) —
/// this function runs entirely server-side against local SQLite state,
/// so it does not touch the deliberate PostToolUse latency contract
/// documented on `libra-governor-cli`'s `hook_post_tool_use` module.
pub(crate) fn handle_tool_invoked(
    session_id: &str,
    tool_name: &str,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<(), DaemonError> {
    handle_tool_invoked_for_lane(
        session_id,
        session_id,
        tool_name,
        ledger,
        current_task,
        config,
    )
}

/// `session_id` is the host's session (the shared budget's holds are its
/// own); `lane` is the legacy ledger key whose counter, streak, task and
/// replan state this event belongs to -- a subagent's call must not feed
/// its parent's (see [`crate::legacy_executor`]).
fn handle_tool_invoked_for_lane(
    session_id: &str,
    lane: &str,
    tool_name: &str,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<(), DaemonError> {
    handle_tool_invoked_for_provider_lane(
        session_id,
        lane,
        None,
        tool_name,
        ledger,
        current_task,
        config,
    )
}

/// As [`handle_tool_invoked_for_lane`], for a request that names its
/// `provider`. The shared-budget heartbeat renews the hold of the budget lane
/// that provider maps to (HORO-2281), never another provider's hold that
/// happens to share the raw session id.
fn handle_tool_invoked_for_provider_lane(
    session_id: &str,
    lane: &str,
    provider: Option<&str>,
    tool_name: &str,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<(), DaemonError> {
    let now = time::OffsetDateTime::now_utc();
    // Best-effort keep-alive for the session's shared-budget holds. It runs
    // before the early returns below (the local budget needs no
    // pre-established session) and can never fail the tool event. A provider
    // the budget does not serve renews nothing, and the Codex lane stays inert
    // here until its settlement exists (HORO-2282): no Codex hold can exist,
    // and this keeps that from resting on that invariant alone.
    if crate::shared_budget::is_claude_provider(provider) {
        if let Ok(budget_lane) = crate::shared_budget::client_lane(session_id, provider) {
            if let Err(e) =
                crate::shared_budget::heartbeat(ledger, &config.shared_budget, &budget_lane)
            {
                log::append_line(&config.log_path, &format!("shared budget heartbeat: {e}"));
            }
        }
    }
    ledger.increment_tool_call_count(lane)?;
    let same_tool_streak = ledger.record_tool_invocation(lane, tool_name, now)?;

    let Some(task_id) = ledger.task_id_for_session(lane)? else {
        return Ok(());
    };
    let Some(plan_id) = ledger.in_flight_plan_for_session(lane)? else {
        return Ok(());
    };
    let Some(plan) = ledger.get_plan(plan_id)? else {
        return Ok(());
    };
    // No `TaskFeatures` recorded on the in-flight plan (a pre-MVP-2 plan,
    // impossible in a fresh deployment): nothing to bucket a remaining
    // estimate against. Honestly skip replanning rather than guessing —
    // matches this crate's `resource_quantiles` precedent of returning
    // "unavailable" over fabricating a number.
    let Some(task_features) = plan.task_features.clone() else {
        return Ok(());
    };

    let total_tool_calls = ledger.tool_call_count_for_session(lane)?;
    // Two columns of the bounded window, not whole receipts: this runs on every
    // tool call and needs only each receipt's features and tool-call count.
    let tool_call_history = ledger.tool_call_history_for_estimation(&task_features.repo_key)?;
    let typical_tool_calls =
        typical_tool_call_count_from_counts(&tool_call_history, &task_features);

    // Hysteresis state is fetched up front (not just for the cooldown/
    // max-count check below) because `tool_call_count_at_last_replan` is
    // also the re-baseline for material-event detection: `total_tool_calls`
    // is the turn's raw *cumulative* count (reset at each fresh Preflight), which never goes back down within a turn,
    // so comparing it directly against `typical` would keep flagging every
    // tool call as "material" for the rest of the session once the first
    // deviation fires. `calls_since_last_replan` measures fresh evidence
    // since the plan was last adjusted — see
    // `libra_governor_domain::ReplanHysteresisState` docs.
    let hysteresis_state = ledger.replan_state_for_task(task_id)?;
    let calls_since_last_replan =
        total_tool_calls.saturating_sub(hysteresis_state.tool_call_count_at_last_replan);

    let loop_signal = possible_tool_loop(same_tool_streak, DEFAULT_LOOP_STREAK_THRESHOLD);
    let count_signal = tool_call_count_is_material(calls_since_last_replan, typical_tool_calls);

    // HORO-1669: record a shadow progressive decision whenever either the
    // existing material-event gate fires, OR the cadence interval has
    // elapsed — purely additive, never altering what happens below. This
    // keeps `Request::ToolInvoked` cheap on every call that hits neither
    // gate (no history read, no estimate), honoring that request's own
    // latency commitment, while still giving HORO-1673 a steady stream of
    // shadow decisions to compare against eventual outcomes.
    let last_progressive_at = ledger.last_shadow_decision_at(task_id)?;
    let cadence_due = match last_progressive_at {
        None => true,
        Some(last) => {
            (now - last).whole_seconds().max(0) as u64 >= config.progressive_interval_secs
        }
    };
    // The full bounded history is read only when something below uses it: the
    // shadow decision (a gate hit or the cadence) and the replan estimate (which
    // requires `loop_signal || count_signal`). Every other tool call stops here.
    let history = if loop_signal || count_signal || cadence_due {
        ledger.receipts_for_estimation(&task_features.repo_key)?
    } else {
        Vec::new()
    };
    if loop_signal || count_signal || cadence_due {
        let regime = current_regime(config, &task_features.feature_schema_version);
        let task_account = AccountId::for_task(task_id);
        let spend_so_far = ledger.account_spend(task_account, SpendScope::Inclusive)?;
        let (active_lease_count, child_account_count) = ledger.subtree_counts(task_account)?;
        let (gateway_request_count, _) = ledger.gateway_spend_for_task(task_id)?;
        let evidence = ProgressEvidence {
            // Time elapsed under *this* plan's estimate — the quantity
            // `remaining_bucketed` conditions the base `Estimate`'s
            // distribution on, not time since the last replan (a
            // different plan may have produced a different estimate).
            elapsed_secs: (now - plan.created_at).whole_seconds().max(0) as u64,
            spend_so_far,
            tool_calls_total: total_tool_calls,
            tool_calls_since_last_replan: calls_since_last_replan,
            same_tool_streak,
            plan_revision: plan.contract_revision,
            auto_replan_count: hysteresis_state.auto_replan_count,
            active_lease_count,
            child_account_count,
            gateway_request_count,
            observed_at: now,
        };
        let remaining = remaining_bucketed(&history, &task_features, &regime, &evidence);
        let decision = propose_runtime_decision(
            &config.policy,
            &config.policy.quality_floor,
            &remaining,
            now,
        );
        let shadow = Shadow::record(decision);
        ledger.record_shadow_decision(
            task_id,
            plan_id,
            lane,
            &shadow,
            evidence.elapsed_secs,
            total_tool_calls,
            now,
            &config.policy,
            &PersistedPins::current(),
        )?;
    }

    if !loop_signal && !count_signal {
        return Ok(());
    }

    let (trigger, detail) = if loop_signal {
        (
            ReplanTriggerKind::PossibleToolLoop,
            format!("{tool_name} invoked {same_tool_streak} times in a row"),
        )
    } else {
        let typical_desc = typical_tool_calls
            .map(|t| t.to_string())
            .unwrap_or_else(|| {
                format!("unknown (absolute fallback {ABSOLUTE_TOOL_CALL_COUNT_FALLBACK})")
            });
        (
            ReplanTriggerKind::ToolCallCountExceeded,
            format!(
                "{calls_since_last_replan} tool calls since the last replan vs. typical {typical_desc}"
            ),
        )
    };

    match evaluate_hysteresis(&config.replan_hysteresis, &hysteresis_state, now) {
        HysteresisOutcome::SuppressedCooldown => {
            log::append_line(
                &config.log_path,
                &format!(
                    "replan suppressed by cooldown for task {task_id}: {trigger:?} ({detail})"
                ),
            );
            return Ok(());
        }
        HysteresisOutcome::EscalateApprovalNeeded => {
            log::append_line(
                &config.log_path,
                &format!(
                    "material event for task {task_id} escalated (auto-replan budget \
                     exhausted): {trigger:?} ({detail})"
                ),
            );
            if let Some(summary) = current_task.as_mut() {
                if summary.task_id == task_id {
                    summary.replan_state = ReplanState::EscalatedAwaitingApproval;
                }
            }
            return Ok(());
        }
        HysteresisOutcome::Allow => {}
    }

    let regime = current_regime(config, &task_features.feature_schema_version);
    let base_estimate = estimate_bucketed(&history, &task_features, &regime);
    let remaining = RemainingEstimate::from_bucketed(base_estimate);
    let reason = ReplanReason::new(trigger, detail);

    // HORO-1146 gate finding #2: the plan this replan is about to
    // supersede may itself have been Denied, or left ApprovalRequired,
    // at its own preflight — work still proceeds after either outcome
    // (hooks are advisory-only, ADR 0001), so a task reaching this
    // replan trigger with a non-admitted plan is expected, not a bug to
    // filter upstream. What must not happen is this replan silently
    // committing real ledger capacity (`ReservationClass::RequiredWork`)
    // on behalf of a task that was never actually authorized to spend
    // it — `handle_preflight` writes no reservation for either Deny or
    // ApprovalRequired, so the replan path must honor the same rule for
    // both, not just Deny. The prior plan's admission is carried forward
    // onto the new plan (rather than defaulting to `None`) so a second,
    // later replan in the same non-admitted chain also sees it and also
    // skips reserving, instead of the signal being lost the moment this
    // replan's own plan is superseded in turn.
    let was_not_admitted = matches!(
        plan.admission,
        Some(Admission::Deny(_)) | Some(Admission::ApprovalRequired(_))
    );
    let mut new_plan = ExecutionPlan::new(
        task_id,
        plan.contract_revision,
        plan.recon_snapshot_ref.clone(),
        now,
    )
    .with_estimate(remaining.estimate.clone())
    .with_task_features(Some(task_features))
    .with_replan_linkage(plan.id, reason.clone());
    if let Some(admission) = plan.admission.clone() {
        new_plan = new_plan.with_admission(admission);
    }
    ledger.insert_plan(&new_plan)?;
    ledger.supersede_in_flight_preflights(lane)?;
    ledger.record_preflight(lane, task_id, new_plan.id, now)?;

    // Recompute and re-reserve against the replan's remaining estimate
    // (HORO-1141): the superseded plan's envelope is refunded, not
    // stranded `active` forever, and the Completion Reserve is
    // recalculated against fresh evidence rather than staying pinned to
    // the original (now-stale) preflight's estimate.
    ledger.release_active_for_plan(task_id, plan.id, now)?;
    if let Some(contract) = ledger.latest_contract(task_id)? {
        let reserve_estimate =
            completion_reserve_for(&contract, Some(&remaining.estimate), &config.policy);
        match ledger.adjust_completion_reserve(
            task_id,
            reserve_estimate.amount,
            reserve_estimate.basis,
            now,
        )? {
            libra_governor_ledger::AdjustOutcome::Insufficient { available, .. } => {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: replan could not raise completion reserve to \
                         {reserve_estimate:?} — only {available:?} of headroom available"
                    ),
                );
            }
            libra_governor_ledger::AdjustOutcome::Adjusted { .. }
            | libra_governor_ledger::AdjustOutcome::NoBudget => {}
        }

        if let Some(budget) = ledger.task_budget(task_id)? {
            // Same fallback as `handle_preflight_prepared`'s own
            // `requested` (HORO-1727 Decision B) — this replan path does
            // not re-evaluate policy at all (`was_not_admitted` carries
            // the prior plan's admission forward instead), so no turn
            // gate is added here; only the fallback-request figure
            // changes.
            let requested = remaining
                .estimate
                .resource_p80
                .filter(|amount| amount.kind() == budget.resource_kind)
                .unwrap_or(config.policy.turn_fallback_request());
            let work_envelope_value =
                (requested.as_f64() - reserve_estimate.amount.as_f64()).max(0.0);
            let work_envelope =
                ResourceAmount::from_kind_f64(budget.resource_kind, work_envelope_value);
            // Same mutual exclusion as `handle_preflight`'s: with the
            // gateway on, the per-request reservations are the envelope.
            if was_not_admitted {
                // HORO-1146 gate finding #2: the plan this replan
                // supersedes was Denied or left ApprovalRequired at its
                // own preflight — do not reserve capacity on behalf of a
                // task that was never actually admitted. The Completion
                // Reserve adjustment above still runs (it protects
                // required completion work regardless of admission
                // outcome); only this optional-work reservation is
                // skipped.
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: replan skipped reserving the recomputed work envelope \
                         — the plan being replaced was not admitted (Deny or ApprovalRequired)"
                    ),
                );
            } else if gateway_is_running(config) {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "task {task_id}: gateway enabled — replan reserves no plan-level work \
                         envelope; per-request gateway reservations carry it"
                    ),
                );
            } else {
                match ledger.reserve(ReserveRequest {
                    task_id,
                    session_id: lane,
                    plan_id: Some(new_plan.id),
                    class: ReservationClass::RequiredWork,
                    amount: work_envelope,
                    idempotency_key: &format!("plan:{}", new_plan.id.0),
                    now,
                    ttl_secs: config.reservation_ttl_secs,
                })? {
                    ReserveOutcome::Granted(_) | ReserveOutcome::AlreadyGranted(_) => {}
                    ReserveOutcome::Insufficient { available, .. } => {
                        log::append_line(
                            &config.log_path,
                            &format!(
                                "task {task_id}: replan could not reserve the recomputed work \
                             envelope — only {available:?} available"
                            ),
                        );
                    }
                    ReserveOutcome::NoBudget => {
                        log::append_line(
                            &config.log_path,
                            &format!(
                                "task {task_id}: replan reserve attempted with no task_budgets row"
                            ),
                        );
                    }
                }
            }
        }
    }

    ledger.insert_replan_event(&ReplanRecord {
        id: ReplanId::new(),
        task_id,
        prior_plan_id: plan.id,
        new_plan_id: new_plan.id,
        reason: reason.clone(),
        remaining_estimate: remaining.clone(),
        created_at: now,
    })?;
    ledger.record_replan_for_task(task_id, now, total_tool_calls)?;
    // Also re-baseline the loop-streak signal: without this, the very
    // next repeated tool call would look like a continuation of the
    // already-replanned-on streak rather than fresh evidence.
    ledger.reset_tool_streak(lane)?;
    let auto_replan_count = hysteresis_state.auto_replan_count + 1;

    // Event delivery (HORO-1174): a `replan` event, whenever a replan
    // actually lands. Deliberately no HTTP or ledger-enqueue on the
    // `ToolInvoked` path itself — only here, after a replan has cleared
    // hysteresis and been recorded, keeping `handle_tool_invoked`'s cheap
    // common case (no material event) untouched.
    if let Some(events) = &extension_runtime(config).events {
        if events.kinds.contains(&EventKind::Replan) {
            let data = libra_governor_extension::ReplanEventData {
                task_id,
                prior_plan_id: plan.id,
                new_plan_id: new_plan.id,
                trigger: reason.trigger,
                detail: reason.detail.clone().unwrap_or_default(),
                auto_replan_count,
                remaining_duration_p80_secs: remaining.estimate.duration_p80_secs,
                remaining_confidence: remaining.estimate.confidence,
            };
            let envelope =
                EventEnvelope::new(EventKind::Replan, env!("CARGO_PKG_VERSION"), data, now);
            if let Ok(bytes) = envelope.to_json_bytes() {
                if let Err(e) = extension_authority::enqueue_event(
                    ledger,
                    envelope.event_id,
                    EventKind::Replan,
                    &format!("plan:{}", new_plan.id.0),
                    Some(task_id),
                    &bytes,
                    now,
                ) {
                    log::append_line(
                        &config.log_path,
                        &format!("task {task_id}: could not enqueue replan event: {e}"),
                    );
                }
            }
        }
    }

    log::append_line(
        &config.log_path,
        &format!(
            "replan #{auto_replan_count} for task {task_id}: {:?} ({}) — plan {} -> {} \
             (duration P90 {:?}s -> {:?}s, confidence {:?} -> {:?})",
            reason.trigger,
            reason.detail.as_deref().unwrap_or(""),
            plan.id.0,
            new_plan.id.0,
            plan.estimate.as_ref().and_then(|e| e.duration_p90_secs),
            remaining.estimate.duration_p90_secs,
            plan.estimate.as_ref().map(|e| e.confidence),
            remaining.estimate.confidence,
        ),
    );

    if let Some(summary) = current_task.as_mut() {
        if summary.task_id == task_id {
            summary.plan_id = new_plan.id;
            summary.confidence = remaining.estimate.confidence;
            summary.remaining_estimate = remaining.estimate;
            // Derived from the same mapping the `Preflight` dispatch arm
            // uses (`replan_state_for_summary`), not constructed inline
            // as `Replanned { count: auto_replan_count }` — at
            // `auto_replan_count == max_auto_replans` this just-landed
            // replan IS the one that exhausts the budget, so it must
            // render as escalated immediately rather than waiting for
            // the next Preflight to notice (which would otherwise
            // disagree with `evaluate_hysteresis`'s own `>=` check).
            summary.replan_state =
                replan_state_for_summary(ledger, task_id, &config.replan_hysteresis);
        }
    }

    Ok(())
}

/// Finalizes the task bound to `session_id`: computes elapsed duration
/// and gathers the tool-call count, builds an [`ExecutionReceipt`] with
/// `outcome: Unknown` (MVP 1.0 has no automated Completion Contract
/// verification — see crate docs), and persists it. A safe no-op
/// (`FinalizeOutcome::NoActiveTask`) when `session_id` has no task bound
/// to it at all (e.g. `Stop` fired with no preceding `Preflight`).
#[cfg(test)]
pub(crate) fn handle_finalize(
    session_id: &str,
    model: Option<String>,
    provider: Option<String>,
    transcript_path: Option<&str>,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<FinalizeOutcome, DaemonError> {
    handle_finalize_for_lane(
        session_id,
        session_id,
        model,
        provider,
        transcript_path,
        None,
        ledger,
        current_task,
        config,
    )
}

/// `lane` is the lane the request names (see [`crate::legacy_executor`]);
/// the lane actually finalized is [`resolve_finalize_lane`]'s choice, so a
/// `Stop` always closes what `Preflight` bound. The shared-budget settlement
/// above is keyed by the host's own `session_id` and is deliberately not
/// re-keyed: a subagent's transcript is settled by `SubagentStop`, not here.
#[allow(clippy::too_many_arguments)]
fn handle_finalize_for_lane(
    session_id: &str,
    lane: &str,
    model: Option<String>,
    provider: Option<String>,
    transcript_path: Option<&str>,
    prompt_id: Option<&str>,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
) -> Result<FinalizeOutcome, DaemonError> {
    // Claude Code lane only (HORO-2281): a Codex `Finalize` carrying the same raw
    // session id must not settle or sweep a Claude hold with a Claude reader.
    // The local monthly shared budget (HORO-2196, ADR-0026): settle the
    // session's turn hold from the priced transcript window. It needs no
    // preflight task, so it runs before and independently of the legacy
    // finalization below, and only when a shared-budget file is in force --
    // with none, nothing here is consulted or written and `Finalize`
    // behaves exactly as it did. A failure is logged and never fails the
    // receipt: the unsettled hold simply stays reserved until its TTL
    // reclaims it, which over-reserves and never under-reserves.
    if config.shared_budget.is_configured()
        && crate::shared_budget::is_claude_provider(provider.as_deref())
    {
        // `settle_turn` takes a lane key, so the client id is validated here.
        let settled = match crate::shared_budget::client_lane(session_id, provider.as_deref()) {
            Ok(lane) => crate::shared_budget::settle_turn(
                ledger,
                &config.shared_budget,
                &lane,
                transcript_path,
                prompt_id,
            ),
            Err(_) => Ok(crate::shared_budget::TurnSettlement::NotApplicable),
        };
        match settled {
            Ok(settlement) => log::append_line(
                &config.log_path,
                &format!(
                    "lane {}: {}",
                    crate::shared_budget::opaque_id(session_id),
                    settlement.label()
                ),
            ),
            Err(e) => log::append_line(
                &config.log_path,
                &format!("shared budget settlement error: {e}"),
            ),
        }
        // Subagent files lag their own SubagentStop; top them up now.
        if let Some(path) = transcript_path {
            let swept = crate::shared_budget::sweep_subagent_transcripts(
                ledger,
                &config.shared_budget,
                session_id,
                path,
            );
            if swept > 0 {
                log::append_line(
                    &config.log_path,
                    &format!(
                        "lane {}: shared budget swept {swept} subagent transcript(s)",
                        crate::shared_budget::opaque_id(session_id)
                    ),
                );
            }
        }
    }
    let lane = resolve_finalize_lane(ledger, session_id, lane)?;
    // Legacy preflights remain in_flight after their receipt is recorded.
    // A replay has no new legacy receipt to write, but must still run the
    // independent shared-budget settlement and sweep above.
    if let Some(task_id) = ledger.task_id_for_session(lane)? {
        if let Some(plan_id) = ledger.in_flight_plan_for_session(lane)? {
            if ledger.receipt_exists(task_id, plan_id)? {
                return Ok(FinalizeOutcome::NoActiveTask);
            }
        }
    }
    finalize_with_usage(
        lane,
        model,
        provider,
        ledger,
        current_task,
        config,
        |usage_window_start| match transcript_path {
            Some(path) => crate::usage::observe_transcript_window(
                std::path::Path::new(path),
                usage_window_start,
                crate::usage::DEFAULT_SCAN_CAP_BYTES,
            ),
            None => crate::usage::UsageObservation::Unavailable(
                crate::usage::UsageUnavailable::NoTranscriptPath,
            ),
        },
    )
}

/// The lane a `Finalize` closes: the one `Preflight` actually bound for this
/// turn. `Stop` is the main thread's hook, but a host may still forward an
/// `agent_id` on it (or on the tool calls but not the prompt), and a derived
/// lane that never had a preflight has no task to close -- finalizing it would
/// answer `NoActiveTask`, write no receipt and leave the reservation held. So
/// a derived lane with no active task falls back to the session's own lane;
/// a derived lane that does have one (the `--agent` main thread, whose prompt
/// carried the same id) is kept. Never the reverse: a request with no agent
/// does not search the session's agent lanes.
fn resolve_finalize_lane<'a>(
    ledger: &LedgerStore,
    session_id: &'a str,
    lane: &'a str,
) -> Result<&'a str, DaemonError> {
    if lane != session_id && !lane_has_active_task(ledger, lane)? {
        return Ok(session_id);
    }
    Ok(lane)
}

fn lane_has_active_task(ledger: &LedgerStore, lane: &str) -> Result<bool, DaemonError> {
    Ok(ledger.task_id_for_session(lane)?.is_some()
        && ledger.in_flight_plan_for_session(lane)?.is_some())
}

/// The full finalize-with-usage logic (HORO-1725), split out of
/// [`handle_finalize`] (HORO-1863) so the Execution Owner `Stop` route can
/// reuse every "exactly one active reservation", ledger-write, and receipt
/// step byte-for-byte, while supplying its own `observe` closure instead of
/// the legacy session-window reader.
///
/// `observe` receives `usage_window_start` because the legacy caller's
/// window is session-shaped and needs it to compute its reader's window;
/// the owner route's observation is already fully computed (bounded,
/// pure, and finished before any ledger write — see `execution_owner.rs`)
/// before this function is ever called, so its closure ignores the
/// argument and returns that precomputed value.
pub(crate) fn finalize_with_usage(
    session_id: &str,
    model: Option<String>,
    provider: Option<String>,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &DaemonConfig,
    observe: impl FnOnce(time::OffsetDateTime) -> crate::usage::UsageObservation,
) -> Result<FinalizeOutcome, DaemonError> {
    let Some(task_id) = ledger.task_id_for_session(session_id)? else {
        return Ok(FinalizeOutcome::NoActiveTask);
    };
    let Some(plan_id) = ledger.in_flight_plan_for_session(session_id)? else {
        return Ok(FinalizeOutcome::NoActiveTask);
    };
    let Some(plan) = ledger.get_plan(plan_id)? else {
        return Ok(FinalizeOutcome::NoActiveTask);
    };

    let sync_guarantee = crate::shared_budget::running_sync_guarantee(
        ledger,
        &config.shared_budget,
        session_id,
        provider.as_deref(),
    );
    let now = time::OffsetDateTime::now_utc();
    // Anchored to the start of *this plan's lineage*, not to the start of
    // the session (HORO-1723). `session_tasks.created_at` is written
    // exactly once per session, so measuring from it made every receipt
    // report the session's age: successive Stops in one long session each
    // recorded a larger duration than the last (up to ~169 h observed on
    // a real store), and all of them became estimator samples. The error
    // equals the session's age, so it is invisible wherever sessions are
    // seconds old — which is every test and every CI run.
    //
    // Walking the replan lineage rather than taking `plan.created_at`
    // directly matters because a replan supersedes the in-flight plan
    // mid-turn; the plan being finalized is then not the one the turn
    // started with.
    let started_at = ledger
        .plan_lineage_started_at(plan_id)?
        .unwrap_or(plan.created_at);
    let elapsed_secs = (now - started_at).whole_seconds().max(0) as u64;
    let tool_call_count = ledger.tool_call_count_for_session(session_id)?;

    // Measured host usage for the window this receipt covers
    // (HORO-1725). The window runs from this task's previous receipt to
    // now, so successive receipts tile the session's spend: each token
    // the host recorded falls inside exactly one window.
    //
    // `started_at` is the obvious alternative and it is not equivalent.
    // It already excludes earlier turns (HORO-1723 scoped it to the plan
    // lineage, so it cannot double-count), but it is *later* than the
    // previous receipt, and the gap between the two is real: a host keeps
    // writing assistant records after `Stop` fires — a compaction, a
    // continuation, a subagent finishing — and every token in that gap
    // would be attributed to no receipt at all. Spend that is silently
    // dropped biases the estimator low, which is the same class of
    // dishonesty as inventing one.
    //
    // The boundary is inclusive at the lower end, so a record timestamped
    // to the exact nanosecond of a receipt would be counted by both
    // windows. Not worth a second comparison path to close: the
    // alternative is dropping it from both.
    //
    // The premise this code used to state — that Claude Code's hook
    // payloads expose no token data — was wrong, and it was expensive.
    // The payload carries `transcript_path`, and the host writes the four
    // per-turn counts into that file. With `actual_usage` left empty,
    // `resource_quantiles` had nothing to work from, `resource_p80` was
    // unconditionally `None`, admission fell back to
    // `policy.resource.target` for every task, and every reservation on a
    // live store held the identical constant.
    let usage_window_start = ledger
        .last_receipt_recorded_at(task_id)?
        .unwrap_or(started_at);
    let observation = observe(usage_window_start);
    // One `Tokens` entry or none — never a second amount of the same
    // kind, which `resource_quantiles` would treat as an independent
    // sample and skew its own quantiles with.
    let actual_usage: Vec<ResourceAmount> = match observation.measured() {
        Some(measured) => vec![ResourceAmount::Tokens(measured.fresh_tokens())],
        None => vec![],
    };
    log::append_line(
        &config.log_path,
        &format!(
            "task {task_id}: host usage {} for window since {}",
            observation.reason_label(),
            usage_window_start
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| "unknown".to_string()),
        ),
    );

    // MVP 1.0 has no automated Completion Contract verification (no
    // test-running integration): outcome is always `Unknown` here,
    // structurally correct per `ExecutionOutcome`'s own docs — a task
    // must never be inferred "done" merely because the session stopped.
    // An empty `actual_usage` now means only what it says: no measurement
    // was available (no transcript, unreadable, or a window too large to
    // read within the scan cap). It is never a fabricated or zeroed
    // amount.
    let receipt = ExecutionReceipt::new(
        task_id,
        plan.contract_revision,
        plan_id,
        elapsed_secs,
        actual_usage,
        ExecutionOutcome::Unknown,
        now,
    )
    .with_tool_call_count(tool_call_count)
    .with_model(model)
    .with_provider(provider)
    .with_task_features(plan.task_features.clone())
    .with_regime(Some(current_regime(
        config,
        plan.task_features
            .as_ref()
            .map(|tf| tf.feature_schema_version.as_str())
            .unwrap_or(libra_governor_domain::FEATURE_SCHEMA_VERSION),
    )));

    // Settle every reservation still active on this plan (HORO-1141),
    // with the measured amount when there is one (HORO-1725).
    //
    // `settle(id, Some(amount))` records `usage_known = true`;
    // `settle(id, None)` falls back to the full reserved amount and
    // records `usage_known = false`. That flag is the provenance
    // distinction a downstream consumer needs in order not to mistake a
    // conservative placeholder for an observation, and it already
    // existed — what was missing was ever having a real figure to pass.
    //
    // Only attributed when the plan has exactly ONE active reservation.
    // The measurement is a single aggregate for the whole window; with
    // two or more concurrent envelopes there is no evidence for how to
    // divide it, and splitting it on a guess would write a precise-looking
    // number that no observation supports. Those settle conservatively
    // instead, which is visible as `usage_known = false` rather than
    // silent.
    let active_reservations: Vec<_> = ledger
        .reservations_for_task(task_id)?
        .into_iter()
        .filter(|r| r.plan_id == Some(plan_id) && r.state == ReservationState::Active)
        .collect();
    let attributable = if active_reservations.len() == 1 {
        observation.measured().map(|m| m.fresh_tokens())
    } else {
        None
    };
    for reservation in active_reservations {
        // Kind-matched before it is offered: `settle` rejects a mismatch
        // outright, and a token measurement must not be pushed at a USD
        // or quota-percent envelope.
        let actual = attributable
            .filter(|_| reservation.amount.kind() == ResourceKind::Tokens)
            .map(ResourceAmount::Tokens);
        ledger.settle(reservation.id, actual, now)?;
    }
    let reservation_evidence = ledger.reservation_evidence(task_id)?;
    let receipt = receipt.with_reservation_evidence(reservation_evidence);

    // Keep the opt-in metadata sync's pricing version current (a no-op unless
    // sync is active). Sync state never decides whether the receipt is written.
    let _ = ledger.sync_note_pricing_version(libra_governor_gateway::pricing::PRICING_VERSION);
    ledger.insert_receipt_with_sync_context(
        &receipt,
        libra_governor_ledger::SyncReceiptContext {
            guarantee: sync_guarantee,
            max_auto_replans: Some(config.replan_hysteresis.max_auto_replans),
        },
    )?;

    // Event delivery (HORO-1174): an `outcome` event reflecting the
    // receipt's outcome at finalize time. Source is `governor_local` —
    // this is the daemon's own finalize logic, not an external push.
    if let Some(events) = &extension_runtime(config).events {
        if events.kinds.contains(&EventKind::Outcome) {
            let data = OutcomeEventData {
                task_id,
                plan_id: Some(plan_id),
                outcome_kind: outcome_kind_str(&receipt.outcome).to_string(),
                evidence: receipt.outcome.evidence().to_vec(),
                source: "governor_local".to_string(),
                source_id: None,
                attested_at: now,
            };
            let envelope =
                EventEnvelope::new(EventKind::Outcome, env!("CARGO_PKG_VERSION"), data, now);
            if let Ok(bytes) = envelope.to_json_bytes() {
                if let Err(e) = extension_authority::enqueue_event(
                    ledger,
                    envelope.event_id,
                    EventKind::Outcome,
                    &format!("{task_id}:{}", plan_id.0),
                    Some(task_id),
                    &bytes,
                    now,
                ) {
                    log::append_line(
                        &config.log_path,
                        &format!("task {task_id}: could not enqueue outcome event: {e}"),
                    );
                }
            }
        }
    }

    if current_task.as_ref().map(|t| t.task_id) == Some(task_id) {
        *current_task = None;
    }

    Ok(FinalizeOutcome::Finalized(Box::new(FinalizeResult {
        receipt,
        estimate: plan.estimate,
    })))
}

/// The closed-set tag of an [`ExecutionOutcome`] — used for both the
/// `outcome` event's `outcome_kind` field and `outcome_attestations.outcome_kind`.
pub(crate) fn outcome_kind_str(outcome: &ExecutionOutcome) -> &'static str {
    match outcome {
        ExecutionOutcome::Completed { .. } => "completed",
        ExecutionOutcome::Failed { .. } => "failed",
        ExecutionOutcome::Aborted { .. } => "aborted",
        ExecutionOutcome::Unknown => "unknown",
    }
}

/// Handles a `RecordOutcome` push (HORO-1174, corrected by ADR-0017/
/// HORO-1727): the one new *inbound* path this ticket adds, over the
/// daemon's existing Unix socket. Resolves `task_id`, dedupes on
/// `(task_id, source_id, idempotency_key)`, records the attestation,
/// promotes `receipts.outcome_json` when the source is authoritative,
/// enqueues an `outcome` event, and replies.
///
/// **Every push through this `Request` variant is non-authoritative**
/// (`AttestationSource::Unverified`) — ADR-0017 found that, on this
/// single-workstation, same-OS-user deployment, nothing distinguishes a
/// real external Outcome Provider from the governed agent itself
/// self-attesting: `source_id` is a caller-chosen string with no
/// verification, the daemon's own secret-resolution commands are
/// readable by the same user, and a same-user caller can bypass this
/// path entirely via a direct SQLite write. The stored `source_id` is
/// prefixed `unverified:` so a future verified-provider push (once a
/// genuinely separate-principal deployment exists to activate the
/// authoritative `Provider` variant of `AttestationSource` — see
/// ADR-0017 decision 2) can never land in the same dedupe slot an
/// unverified push already occupies.
///
/// `handle_finalize` never constructs an `AttestationSource` at all: it
/// always records `ExecutionOutcome::Unknown` on the receipt itself, by
/// design (a task must never be inferred "done" merely because the
/// session stopped — see `handle_finalize`'s own doc comment). The
/// `GovernorLocal` and `Agent` variants of `AttestationSource` are both
/// legal values of the enum with no production caller yet.
/// Bundles `Request::RecordOutcome`'s own fields (minus `ledger`/`config`,
/// which are the handler's ambient state, not part of the push itself) —
/// kept to exactly these fields so `handle_record_outcome` stays under
/// clippy's argument-count limit without inventing an unrelated grouping.
struct RecordOutcomePush<'a> {
    task_id: TaskId,
    plan_id: Option<PlanId>,
    source_id: &'a str,
    idempotency_key: &'a str,
    outcome: ExecutionOutcome,
    signed_claim: Option<&'a libra_governor_protocol::SignedOutcomeClaimWire>,
}

fn handle_record_outcome(
    push: RecordOutcomePush<'_>,
    ledger: &mut LedgerStore,
    config: &DaemonConfig,
) -> Result<OutcomeRecordedOutcome, DaemonError> {
    let RecordOutcomePush {
        task_id,
        plan_id,
        source_id,
        idempotency_key,
        outcome,
        signed_claim,
    } = push;
    let now = time::OffsetDateTime::now_utc();

    let outcome_kind = outcome_kind_str(&outcome);
    let evidence_json = serde_json::to_string(outcome.evidence())?;
    let evidence_digest = {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(evidence_json.as_bytes());
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };

    // The authoritative variant of `AttestationSource` is constructed in
    // exactly one place in production (HORO-1727 PR 5b / ADR-0017) — see
    // `outcome_authority_wiring`'s own module docs, and
    // `outcome_authority_not_wired_live.rs`'s allowlist. Verification is
    // attempted against this exact push's own `outcome_kind`/
    // `evidence_digest`/`idempotency_key`, derived above from the same
    // request fields the ledger is about to persist — never a
    // caller-asserted summary that could disagree with the real content.
    let (source, source_str, stored_source_id, came_from_verified_provider) =
        match crate::outcome_authority_wiring::verify_claim(
            config,
            signed_claim,
            crate::outcome_authority_wiring::ClaimSubject {
                task_id,
                plan_id,
                outcome_kind,
                evidence_digest: &evidence_digest,
                idempotency_key,
            },
            now,
        ) {
            Some((verified, provider_id)) => (verified, "provider", provider_id, true),
            None => (
                AttestationSource::Unverified {
                    claimed_source_id: source_id.to_string(),
                },
                "unverified",
                format!("unverified:{source_id}"),
                false,
            ),
        };
    let authoritative = source.is_authoritative();
    debug_assert!(
        authoritative == came_from_verified_provider,
        "handle_record_outcome must only ever be authoritative via a verified provider claim \
         (ADR-0017)"
    );

    let result = ledger.record_outcome_attestation(
        &uuid::Uuid::new_v4().to_string(),
        task_id,
        plan_id,
        source_str,
        Some(&stored_source_id),
        outcome_kind,
        &evidence_json,
        idempotency_key,
        authoritative,
        now,
    )?;

    let (contract_revision, receipt_updated) = match result {
        libra_governor_ledger::RecordAttestationOutcome::NoSuchTask => {
            return Ok(OutcomeRecordedOutcome::NoSuchTask);
        }
        libra_governor_ledger::RecordAttestationOutcome::NoSuchPlan => {
            return Ok(OutcomeRecordedOutcome::NoSuchPlan);
        }
        libra_governor_ledger::RecordAttestationOutcome::Duplicate => {
            return Ok(OutcomeRecordedOutcome::Duplicate);
        }
        libra_governor_ledger::RecordAttestationOutcome::IdempotencyKeyReused => {
            return Ok(OutcomeRecordedOutcome::IdempotencyKeyReused);
        }
        libra_governor_ledger::RecordAttestationOutcome::Recorded {
            contract_revision,
            receipt_updated,
        } => (contract_revision, receipt_updated),
    };

    if let Some(events) = &extension_runtime(config).events {
        if events.kinds.contains(&EventKind::Outcome) {
            let data = OutcomeEventData {
                task_id,
                plan_id,
                outcome_kind: outcome_kind.to_string(),
                evidence: outcome.evidence().to_vec(),
                source: source_str.to_string(),
                source_id: Some(stored_source_id.clone()),
                attested_at: now,
            };
            let dedupe_key = match plan_id {
                Some(plan_id) => format!("{task_id}:{}", plan_id.0),
                None => format!("{task_id}:none:{idempotency_key}"),
            };
            let envelope =
                EventEnvelope::new(EventKind::Outcome, env!("CARGO_PKG_VERSION"), data, now);
            if let Ok(bytes) = envelope.to_json_bytes() {
                if let Err(e) = extension_authority::enqueue_event(
                    ledger,
                    envelope.event_id,
                    EventKind::Outcome,
                    &dedupe_key,
                    Some(task_id),
                    &bytes,
                    now,
                ) {
                    log::append_line(
                        &config.log_path,
                        &format!("task {task_id}: could not enqueue outcome event: {e}"),
                    );
                }
            }
        }
    }

    Ok(OutcomeRecordedOutcome::Recorded(Box::new(
        OutcomeRecordedResult {
            attested: outcome,
            authoritative,
            contract_revision,
            receipt_updated,
        },
    )))
}

/// A gateway start: the id naming this process's holds, and the running
/// gateway (if one is configured and started).
pub struct GatewayStartup {
    pub boot_id: String,
    pub handle: Option<GatewayHandle>,
}

/// The daemon's gateway start sequence, in the order that matters: a fresh
/// boot id, the sweep that books the previous process's still-active gateway
/// holds (whether or not the gateway runs this time), and only then the
/// gateway, which keys its holds `gw:<boot_id>:<request_id>`. The sweep runs
/// first so no hold of the previous process can be mistaken for this one's.
pub fn begin_gateway(ledger: &mut LedgerStore, config: &DaemonConfig) -> GatewayStartup {
    let boot_id = uuid::Uuid::new_v4().simple().to_string();
    sweep_gateway_orphans(ledger, config, &boot_id);
    let handle = start_gateway(config, &boot_id);
    GatewayStartup { boot_id, handle }
}

/// Books the gateway holds a previous daemon process left active, at their
/// reservation. A failure is logged and never stops the daemon: the holds
/// are then booked when they expire.
fn sweep_gateway_orphans(ledger: &mut LedgerStore, config: &DaemonConfig, boot_id: &str) {
    match crate::shared_budget::gateway_orphans_at_start(ledger, &config.shared_budget, boot_id) {
        Ok(booked) if !booked.is_empty() => log::append_line(
            &config.log_path,
            &format!(
                "shared budget: booked {} gateway hold(s) left by a previous process",
                booked.len()
            ),
        ),
        Ok(_) => {}
        Err(e) => log::append_line(
            &config.log_path,
            &format!("shared budget: orphan sweep failed — {e}"),
        ),
    }
}

/// Marks the gateway running for as long as it lives. Dropping it (normal
/// exit, early return, shutdown or an unwinding panic of the gateway thread)
/// marks it stopped, unless a newer gateway has started since.
struct GatewayRunGuard {
    shared: std::sync::Arc<crate::shared_budget::SharedBudgetRuntime>,
    generation: u64,
}

impl GatewayRunGuard {
    fn begin(
        shared: std::sync::Arc<crate::shared_budget::SharedBudgetRuntime>,
        run: crate::shared_budget::GatewayRun,
    ) -> Self {
        let generation = shared.begin_gateway_run(run);
        Self { shared, generation }
    }
}

impl Drop for GatewayRunGuard {
    fn drop(&mut self) {
        self.shared.end_gateway_run(self.generation);
    }
}

/// A running gateway's thread and its shutdown channel.
///
/// Dropping this closes the channel, which the gateway's own shutdown
/// relay observes, ending its accept loop. The thread is deliberately NOT
/// joined on drop: the daemon's `serve` loop only ends when the process
/// is going away anyway, and blocking process exit on an in-flight
/// streaming response would be worse than letting the OS reclaim it.
pub struct GatewayHandle {
    _shutdown: std::sync::mpsc::Sender<()>,
}

/// Starts the optional enforcement gateway, if one is configured
/// (HORO-1144).
///
/// Every failure path here logs and returns `None`, leaving the gateway
/// off and the daemon fully functional. That asymmetry is deliberate and
/// recorded in ADR 0003 §6: the gateway's own admission fails CLOSED
/// (anything it cannot enforce exactly, it refuses), but the daemon's
/// core function fails OPEN (a mistyped upstream host must not take away
/// preflight, estimation, and the ledger).
fn start_gateway(config: &DaemonConfig, boot_id: &str) -> Option<GatewayHandle> {
    let raw = config.gateway.clone()?;
    let policy_kind = config.policy.resource.target.kind();

    let validated = match libra_governor_gateway::config::validate(raw, policy_kind) {
        Ok(validated) => validated,
        Err(e) => {
            log::append_line(
                &config.log_path,
                &format!("gateway disabled: configuration rejected — {e}"),
            );
            return None;
        }
    };

    let ledger = match gateway_authority::open_gateway_ledger(&config.ledger_path) {
        Ok(ledger) => ledger,
        Err(e) => {
            log::append_line(
                &config.log_path,
                &format!("gateway disabled: could not open its own ledger connection — {e}"),
            );
            return None;
        }
    };

    let bind_addr = validated.bind_addr;
    let tier = validated.tier;
    let shared_authority = gateway_authority::LedgerSharedAuthority::new(
        std::sync::Arc::clone(&ledger),
        std::sync::Arc::clone(&config.shared_budget),
        boot_id.to_string(),
        tier == libra_governor_domain::EnforcementTier::GatewayMetered,
    );
    if tier != libra_governor_domain::EnforcementTier::GatewayMetered
        && matches!(
            config.shared_budget.effective().state,
            crate::shared_budget_file::SharedBudgetFileState::Valid(ref cfg)
                if cfg.enforcement == crate::shared_budget_file::Enforcement::Gateway
        )
    {
        log::append_line(
            &config.log_path,
            "shared-budget enforcement=gateway needs a governor_held gateway; this gateway \
             passes the caller's credential through, so every metered request is refused \
             (shared_budget_unavailable) until the file or the gateway changes",
        );
    }
    let mut runtime_config = libra_governor_gateway::server::GatewayRuntimeConfig::new(
        validated,
        std::sync::Arc::new(gateway_authority::LedgerSpendAuthority::new(
            std::sync::Arc::clone(&ledger),
        )),
        std::sync::Arc::new(gateway_authority::LedgerRequestRecorder::new(
            ledger,
            config.log_path.clone(),
        )),
        std::sync::Arc::clone(&config.gateway_stats),
    );
    runtime_config.session_header = config.gateway_session_header.clone();
    runtime_config = runtime_config.with_shared_budget(std::sync::Arc::new(shared_authority));

    // Resolving the credential and the capability token happens inside
    // `build_state`, eagerly — a gateway that started and only then
    // discovered it has no credential would already have told the user it
    // was protecting them. It is done here, on the daemon's own thread,
    // so the failure is reportable before anything starts listening.
    if let Err(e) = libra_governor_gateway::server::build_state(&runtime_config) {
        log::append_line(
            &config.log_path,
            &format!("gateway disabled: startup failed — {e}"),
        );
        return None;
    }

    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
    let log_path = config.log_path.clone();
    // Marked running before the thread starts (a bind error inside
    // `run_gateway` must clear it after, never race it) and cleared when the
    // thread ends for any reason, so Admit and Check see what is real.
    let run_guard = GatewayRunGuard::begin(
        std::sync::Arc::clone(&config.shared_budget),
        if tier == libra_governor_domain::EnforcementTier::GatewayMetered {
            crate::shared_budget::GatewayRun::GovernorHeld
        } else {
            crate::shared_budget::GatewayRun::PassThrough
        },
    );
    // The guard moves into the closure, so a failed spawn drops it (and
    // clears the state) too.
    let spawned = std::thread::Builder::new()
        .name("libra-gateway".to_string())
        .spawn(move || {
            let _run_guard = run_guard;
            #[cfg(test)]
            gateway_fault::panic_if_armed(&log_path);
            if let Err(e) = libra_governor_gateway::server::run_gateway(runtime_config, shutdown_rx)
            {
                log::append_line(&log_path, &format!("gateway stopped: {e}"));
            }
        });
    if spawned.is_err() {
        return None;
    }

    log::append_line(
        &config.log_path,
        &format!("gateway listening on {bind_addr} at tier {tier:?}"),
    );
    Some(GatewayHandle {
        _shutdown: shutdown_tx,
    })
}

/// Test-only fault injection: a panic in the gateway thread, keyed by the
/// daemon log path so parallel tests cannot trip each other's gateway.
#[cfg(test)]
mod gateway_fault {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static ARMED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub fn arm(log_path: &Path) {
        ARMED.lock().unwrap().push(log_path.to_path_buf());
    }

    pub fn panic_if_armed(log_path: &Path) {
        if ARMED.lock().unwrap().iter().any(|p| p == log_path) {
            panic!("injected gateway thread panic");
        }
    }
}

/// A running extension event dispatcher's thread and its shutdown
/// channel. Same drop semantics as [`GatewayHandle`].
pub struct ExtensionDispatcherHandle {
    _shutdown: std::sync::mpsc::Sender<()>,
}

/// Forces [`extension_runtime`]'s one-time validation (and therefore any
/// configured `secret_command` subprocess resolution) before the accept
/// loop begins, and starts the event-dispatcher thread if and only if
/// `extensions.events` is configured — see `crates/extension::dispatcher`
/// docs on why an absent `events` surface must not start a thread at
/// all.
fn start_extensions(config: &DaemonConfig) -> Option<ExtensionDispatcherHandle> {
    let runtime = extension_runtime(config);
    let events = runtime.events.clone()?;

    let ledger = match extension_authority::open_extension_ledger(&config.ledger_path) {
        Ok(ledger) => ledger,
        Err(e) => {
            log::append_line(
                &config.log_path,
                &format!(
                    "extension events disabled: could not open its own ledger connection — {e}"
                ),
            );
            return None;
        }
    };
    let queue: std::sync::Arc<dyn libra_governor_extension::DeliveryQueue> =
        std::sync::Arc::new(extension_authority::LedgerDeliveryQueue::new(ledger));

    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("libra-extension-dispatcher".to_string())
        .spawn(move || {
            libra_governor_extension::run_dispatcher(events, queue, shutdown_rx);
        })
        .ok()?;

    Some(ExtensionDispatcherHandle {
        _shutdown: shutdown_tx,
    })
}

/// Answers a `GatewayStatus` request from state the daemon already holds.
///
/// Read-only by construction — there is no request variant that starts,
/// stops, or reconfigures the gateway, because a security boundary a
/// client can switch off over an IPC socket is not one.
fn gateway_status(config: &DaemonConfig) -> GatewayStatusResult {
    let snapshot = config.gateway_stats.snapshot();
    let policy_kind = config.policy.resource.target.kind();

    let (running, disabled_reason, capabilities, bind_addr) = match config.gateway.clone() {
        None => (
            false,
            Some("no gateway is configured (DaemonConfig.gateway is None)".to_string()),
            Some(libra_governor_domain::EnforcementCapabilities::for_tier(
                libra_governor_domain::EnforcementTier::HooksOnly,
                libra_governor_gateway::pricing::PRICING_VERSION,
            )),
            None,
        ),
        Some(raw) => match libra_governor_gateway::config::validate(raw, policy_kind) {
            Ok(_)
                if config.shared_budget.gateway_run()
                    == crate::shared_budget::GatewayRun::Stopped =>
            {
                (
                    false,
                    Some(
                        "the gateway is configured but not running (its start failed or it \
                     stopped); see the daemon log"
                            .to_string(),
                    ),
                    None,
                    None,
                )
            }
            Ok(validated) => (
                true,
                None,
                Some(libra_governor_domain::EnforcementCapabilities::for_tier(
                    validated.tier,
                    libra_governor_gateway::pricing::PRICING_VERSION,
                )),
                Some(validated.bind_addr.to_string()),
            ),
            // Re-validating rather than caching the startup result keeps
            // this honest after a config change that has not been
            // restarted into: the reported reason is the reason a restart
            // would hit.
            Err(e) => (false, Some(e.to_string()), None, None),
        },
    };

    GatewayStatusResult {
        running,
        disabled_reason,
        capabilities,
        bind_addr,
        forwarded: snapshot.forwarded,
        denied_budget: snapshot.denied_budget,
        denied_unenforceable: snapshot.denied_unenforceable,
        denied_unauthorized: snapshot.denied_unauthorized,
        approval_gated: snapshot.approval_gated,
        settled_with_known_usage: snapshot.settled_with_known_usage,
        settled_without_usage: snapshot.settled_without_usage,
        upstream_errors: snapshot.upstream_errors,
        bound_violations: snapshot.bound_violations,
    }
}

/// Answers a `Doctor` request (HORO-1150) from state the daemon already
/// holds, plus a fresh re-read of `config.json` (the same
/// re-validate-rather-than-trust-startup-cache pattern [`gateway_status`]
/// already uses, for the same "honest after an unrestarted config
/// change" reason). Every field is a version/count or a
/// presence/absence boolean — never a credential value, and never the
/// `credential_command`'s own captured stdout (this function never runs
/// it).
fn handle_doctor(ledger: &LedgerStore, config: &DaemonConfig) -> DoctorResult {
    let state_dir = config.socket_path.parent();
    let (config_file_present, config_file_valid, config_file_error, running_config_matches_disk) =
        match state_dir {
            Some(dir) => {
                let path = dir.join(crate::config_file::CONFIG_FILE_NAME);
                if !path.exists() {
                    (false, true, None, true)
                } else {
                    match crate::config_file::load_overrides(dir) {
                        Ok(crate::config_file::ConfigOverrides {
                            config_file_present: _,
                            policy: policy_on_disk,
                            gateway: gateway_on_disk,
                            extensions: _extensions_on_disk,
                            launcher: _launcher_on_disk,
                        }) => {
                            // A present, *valid* config.json can still
                            // disagree with what this already-running
                            // daemon holds in memory — the common "edited
                            // config.json, forgot to restart the daemon"
                            // case. Compare the two fields doctor already
                            // reports elsewhere (policy preset, whether a
                            // gateway is configured at all) rather than a
                            // full struct equality, since those are the
                            // only two things `load_overrides` can even
                            // change.
                            let policy_matches = policy_on_disk
                                .as_ref()
                                .map(|p| p.name == config.policy.name)
                                .unwrap_or(true);
                            let gateway_matches =
                                gateway_on_disk.is_some() == config.gateway.is_some();
                            (true, true, None, policy_matches && gateway_matches)
                        }
                        Err(e) => (true, false, Some(e.to_string()), true),
                    }
                }
            }
            // Only reachable if `socket_path` was hand-built with no parent
            // (e.g. a bare relative filename) — never true for a real daemon
            // started via `daemon_cmd::run`, which always joins onto
            // `paths::state_dir()`.
            None => (false, true, None, true),
        };

    // A turn-scoped daemon runs because no config.json existed at start.
    // Any config.json that exists now - valid or rejected, even `{}` -
    // would make the next start lifetime-bounded, so the running daemon
    // no longer matches disk (HORO-1727 S5). The reverse (a lifetime-bounded
    // daemon whose file was deleted) is not flagged: trusted-principal mode
    // shares this dispatch and never has a config.json.
    let running_config_matches_disk = running_config_matches_disk
        && !(config_file_present
            && config.lifetime_scope == libra_governor_domain::LifetimeScope::TurnScoped);

    let schema_version_applied = ledger.schema_version().unwrap_or(0);
    let schema_version_known = libra_governor_ledger::latest_known_version();

    let gw = gateway_status(config);
    // Narrowed to the one distinction that actually varies: whether the
    // daemon itself holds a credential (`GovernorHeld`) versus relaying
    // the agent's own subscription credential through unmodified
    // (`PassThroughSubscription`, where the daemon holds nothing). Any
    // configured `[gateway]` table implies *some* credential_mode, so
    // matching both variants here would just restate `gateway_configured`.
    let gateway_credential_configured = config.gateway.as_ref().is_some_and(|g| {
        matches!(
            g.credential_mode,
            libra_governor_gateway::config::GatewayCredentialMode::GovernorHeld { .. }
        )
    });

    // Presence checks against the raw `config.extensions` (mirrors
    // `gateway_configured` above — no validation, no subprocess exec).
    // `extension_config_error` is deliberately the CACHED startup
    // validation error (from `config.extension_runtime`, read via `get`,
    // never `get_or_init`) rather than a freshly recomputed one: unlike
    // `config_file_error`'s cheap re-parse, re-validating `[extensions]`
    // would re-spawn every configured `secret_command` on every `doctor`
    // call. `get()` returns `None` before `serve()`'s one-time
    // initialization has run (never true for a real daemon reached via
    // its socket — `Doctor` only dispatches after `serve` has already
    // called `start_extensions`).
    let extension_business_context_configured = config
        .extensions
        .as_ref()
        .is_some_and(|e| e.business_context_provider.is_some());
    let extension_policy_webhook_configured = config
        .extensions
        .as_ref()
        .is_some_and(|e| e.policy_webhook.is_some());
    let extension_events_configured = config
        .extensions
        .as_ref()
        .is_some_and(|e| e.events.is_some());
    let extension_events_pending = ledger.pending_delivery_count().unwrap_or(0);
    let extension_config_error = config
        .extension_runtime
        .get()
        .and_then(|rt| rt.config_error.clone());

    DoctorResult {
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: PROTOCOL_VERSION,
        schema_version_applied,
        schema_version_known,
        schema_ahead_of_binary: schema_version_applied > schema_version_known,
        policy_preset: config.policy.name.clone(),
        lifetime_scope: config.lifetime_scope,
        config_file_present,
        config_file_valid,
        config_file_error,
        running_config_matches_disk,
        gateway_configured: config.gateway.is_some(),
        gateway_running: gw.running,
        gateway_disabled_reason: gw.disabled_reason,
        gateway_capabilities: gw.capabilities,
        gateway_credential_configured,
        telemetry_enabled: false,
        extension_business_context_configured,
        extension_policy_webhook_configured,
        extension_events_configured,
        extension_events_pending,
        extension_config_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_bounded_policy_serializes_to_the_pinned_balanced_100k_policy() {
        let pinned = r#"{"policy_schema_version":"policy-v1","name":"balanced","resource":{"mode":"elastic","target":{"kind":"tokens","amount":100000},"elastic_ceiling":{"kind":"tokens","amount":125000},"hard_ceiling":{"kind":"tokens","amount":150000}},"time":{"mode":"elastic","target_secs":3600,"elastic_ceiling_secs":4500,"hard_ceiling_secs":5400,"deadline":null},"quality_floor":{"revision":1,"criteria":[{"description":"required verification (tests/build/lint) passes","required":true}]},"min_confidence":"low","autonomy":"ask_on_approval","turn":{"cold_start_request":{"kind":"tokens","amount":120000},"ceiling":{"kind":"tokens","amount":400000}}}"#;
        assert_eq!(
            serde_json::to_string(&legacy_bounded_policy()).unwrap(),
            pinned
        );
        assert_eq!(default_admission_policy(), legacy_bounded_policy());
    }

    #[test]
    fn bind_or_detect_running_succeeds_on_fresh_path() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("d.sock");
        let listener = bind_or_detect_running(&socket_path).unwrap();
        drop(listener);
    }

    #[test]
    fn bind_or_detect_running_detects_live_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("d.sock");
        let _first = bind_or_detect_running(&socket_path).unwrap();

        let result = bind_or_detect_running(&socket_path);
        assert!(matches!(result, Err(DaemonError::AlreadyRunning(_))));
    }

    #[test]
    fn bind_or_detect_running_recovers_stale_socket_file() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("d.sock");
        {
            // Bind and drop: on Unix this leaves the socket file behind
            // (drop does not unlink), simulating a crashed daemon.
            let _listener = bind_or_detect_running(&socket_path).unwrap();
        }
        assert!(socket_path.exists(), "test setup: stale file must remain");

        let listener = bind_or_detect_running(&socket_path);
        assert!(listener.is_ok(), "must recover from a stale socket file");
    }

    // The Preflight/Status dispatch path (handle_connection -> dispatch ->
    // handle_preflight) is exercised end to end, over a real socket, by
    // `crates/daemon/tests/preflight_integration.rs` via the public
    // `handle_connection` re-export — no need to duplicate that here.

    /// HORO-2197: a subagent's calls carry the parent's `session_id`, so the
    /// parent's counter, same-tool streak and bound task must be untouched by
    /// them.
    #[test]
    fn a_subagents_tool_calls_do_not_touch_the_parents_counter_streak_or_task() {
        use crate::legacy_executor::lane_key;

        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;
        handle_preflight("fix the bug", dir.path(), "sess-1", &mut ledger, &config).unwrap();
        let parent_task = ledger.task_id_for_session("sess-1").unwrap();
        assert!(parent_task.is_some());

        let agent = lane_key("sess-1", Some("agent-1"), Some("claude-code"));
        handle_tool_invoked_for_lane(
            "sess-1",
            "sess-1",
            "Bash",
            &mut ledger,
            &mut current_task,
            &config,
        )
        .unwrap();
        for _ in 0..5 {
            handle_tool_invoked_for_lane(
                "sess-1",
                &agent,
                "Bash",
                &mut ledger,
                &mut current_task,
                &config,
            )
            .unwrap();
        }

        assert_eq!(ledger.tool_call_count_for_session("sess-1").unwrap(), 1);
        assert_eq!(ledger.tool_call_count_for_session(&agent).unwrap(), 5);
        // The parent's own next Bash call is its second in a row, not the
        // seventh the subagent's calls would have made it.
        let streak = ledger
            .record_tool_invocation("sess-1", "Bash", time::OffsetDateTime::now_utc())
            .unwrap();
        assert_eq!(streak, 2);
        // The subagent never inherits the parent's task.
        assert_eq!(ledger.task_id_for_session(&agent).unwrap(), None);
        assert_eq!(ledger.task_id_for_session("sess-1").unwrap(), parent_task);
    }

    fn lane_test_env() -> (tempfile::TempDir, DaemonConfig, LedgerStore) {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();
        (dir, config, ledger)
    }

    /// Prompt carried no agent, the tool calls and the Stop did: the Stop must
    /// still close the parent's turn (receipt written, reservation settled),
    /// and the receipt must count only the parent's own calls.
    #[test]
    fn a_stop_naming_an_agent_still_closes_the_lane_the_prompt_bound() {
        use crate::legacy_executor::lane_key;
        let (dir, config, mut ledger) = lane_test_env();
        let mut current = None;
        handle_preflight("fix", dir.path(), "s", &mut ledger, &config).unwrap();
        let agent = lane_key("s", Some("a-1"), Some("claude-code"));
        handle_tool_invoked_for_lane("s", "s", "Read", &mut ledger, &mut current, &config).unwrap();
        for _ in 0..4 {
            handle_tool_invoked_for_lane("s", &agent, "Bash", &mut ledger, &mut current, &config)
                .unwrap();
        }
        let outcome = handle_finalize_for_lane(
            "s",
            &agent,
            None,
            Some("claude-code".into()),
            None,
            None,
            &mut ledger,
            &mut current,
            &config,
        )
        .unwrap();
        let FinalizeOutcome::Finalized(result) = outcome else {
            panic!("the parent's turn was left open");
        };
        assert_eq!(result.receipt.tool_call_count, 1);
        assert_eq!(ledger.tool_call_count_for_session(&agent).unwrap(), 4);
    }

    /// The `--agent` main thread: prompt and Stop both name the agent, so its
    /// own lane (not the session's) is the one closed.
    #[test]
    fn a_stop_naming_the_agent_the_prompt_named_closes_that_agents_lane() {
        use crate::legacy_executor::lane_key;
        let (dir, config, mut ledger) = lane_test_env();
        let mut current = None;
        let agent = lane_key("s", Some("a-1"), Some("claude-code"));
        handle_preflight_for_lane("fix", dir.path(), "s", &agent, &mut ledger, &config).unwrap();
        handle_tool_invoked_for_lane("s", &agent, "Bash", &mut ledger, &mut current, &config)
            .unwrap();
        let outcome = handle_finalize_for_lane(
            "s",
            &agent,
            None,
            None,
            None,
            None,
            &mut ledger,
            &mut current,
            &config,
        )
        .unwrap();
        assert!(matches!(outcome, FinalizeOutcome::Finalized(r) if r.receipt.tool_call_count == 1));
    }

    /// A subagent's tool call can reach the daemon before the parent's
    /// preflight; it must not create or take the parent's task or counter.
    #[test]
    fn a_subagent_call_before_the_parents_preflight_leaves_the_parent_lane_clean() {
        use crate::legacy_executor::lane_key;
        let (dir, config, mut ledger) = lane_test_env();
        let mut current = None;
        let agent = lane_key("s", Some("a-1"), None);
        handle_tool_invoked_for_lane("s", &agent, "Bash", &mut ledger, &mut current, &config)
            .unwrap();
        assert_eq!(ledger.tool_call_count_for_session("s").unwrap(), 0);
        assert_eq!(ledger.task_id_for_session("s").unwrap(), None);
        handle_preflight("fix", dir.path(), "s", &mut ledger, &config).unwrap();
        handle_tool_invoked_for_lane("s", "s", "Bash", &mut ledger, &mut current, &config).unwrap();
        let outcome = handle_finalize_for_lane(
            "s",
            "s",
            None,
            None,
            None,
            None,
            &mut ledger,
            &mut current,
            &config,
        )
        .unwrap();
        assert!(matches!(outcome, FinalizeOutcome::Finalized(r) if r.receipt.tool_call_count == 1));
    }

    /// Mid-session upgrade: the parent already has raw-session counters from
    /// before subagent calls carried an agent; later subagent calls must not
    /// disturb them.
    #[test]
    fn subagent_calls_after_existing_parent_counters_keep_the_parents_counters() {
        use crate::legacy_executor::lane_key;
        let (dir, config, mut ledger) = lane_test_env();
        let mut current = None;
        handle_preflight("fix", dir.path(), "s", &mut ledger, &config).unwrap();
        for _ in 0..3 {
            handle_tool_invoked_for_lane("s", "s", "Bash", &mut ledger, &mut current, &config)
                .unwrap();
        }
        let agent = lane_key("s", Some("a-1"), None);
        for _ in 0..6 {
            handle_tool_invoked_for_lane("s", &agent, "Bash", &mut ledger, &mut current, &config)
                .unwrap();
        }
        assert_eq!(ledger.tool_call_count_for_session("s").unwrap(), 3);
        assert_eq!(ledger.tool_call_count_for_session(&agent).unwrap(), 6);
    }

    #[test]
    fn finalize_with_no_active_task_is_a_safe_no_op() {
        let mut ledger = LedgerStore::open_in_memory().unwrap();
        let mut current_task = None;
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let outcome = handle_finalize(
            "no-such-session",
            None,
            None,
            None,
            &mut ledger,
            &mut current_task,
            &config,
        )
        .unwrap();
        assert_eq!(outcome, FinalizeOutcome::NoActiveTask);
    }

    #[test]
    fn finalize_after_a_real_preflight_persists_a_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();

        let preflight =
            handle_preflight("fix the bug", dir.path(), "sess-1", &mut ledger, &config).unwrap();
        assert!(
            preflight.estimate.is_some(),
            "preflight must always carry an estimate (cold-start counts)"
        );

        ledger.increment_tool_call_count("sess-1").unwrap();
        ledger.increment_tool_call_count("sess-1").unwrap();

        let mut current_task = Some(TaskSummary {
            task_id: preflight.task_id,
            confidence: preflight.confidence,
            recon_cost_seconds: preflight.recon_cost_seconds,
            plan_id: preflight.plan_id,
            remaining_estimate: preflight.estimate.clone().unwrap(),
            replan_state: ReplanState::Stable,
        });

        let outcome = handle_finalize(
            "sess-1",
            Some("claude-sonnet-5".to_string()),
            Some("claude-code".to_string()),
            // No transcript: this test proves the pre-HORO-1725
            // behavior still holds when a host exposes none.
            None,
            &mut ledger,
            &mut current_task,
            &config,
        )
        .unwrap();
        let FinalizeOutcome::Finalized(result) = outcome else {
            panic!("expected a Finalized outcome after a real preflight");
        };
        assert_eq!(result.receipt.task_id, preflight.task_id);
        assert_eq!(result.receipt.tool_call_count, 2);
        assert_eq!(result.receipt.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(result.receipt.provider.as_deref(), Some("claude-code"));
        assert!(
            result.receipt.regime.is_some(),
            "finalize must attach a regime to every receipt (HORO-1689: a real \
             production ledger was found with regime_json NULL on every real \
             receipt because this field was never set here)"
        );
        assert_eq!(result.receipt.outcome, ExecutionOutcome::Unknown);
        assert!(result.estimate.is_some());
        assert!(
            current_task.is_none(),
            "finalizing the current task must clear statusline state"
        );

        // Machine-readable: the receipt is queryable back out of SQLite.
        let trajectory = ledger.task_trajectory(preflight.task_id).unwrap();
        assert_eq!(trajectory.receipts.len(), 1);
        assert_eq!(trajectory.receipts[0].tool_call_count, 2);
    }

    #[test]
    fn tool_invoked_dispatch_increments_the_session_counter() {
        let mut ledger = LedgerStore::open_in_memory().unwrap();
        let mut current_task = None;
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());

        let response = dispatch(
            Request::ToolInvoked {
                agent_id: None,
                provider: None,
                session_id: "sess-1".to_string(),
                tool_name: "Bash".to_string(),
            },
            &mut ledger,
            &mut current_task,
            &config,
        );
        assert_eq!(response, Response::Ack);
        assert_eq!(ledger.tool_call_count_for_session("sess-1").unwrap(), 1);
    }

    /// Shared `DaemonConfig` builder for this module's tests — every
    /// extension surface off by default. `dir` must outlive the returned
    /// config's paths (caller keeps the `tempfile::TempDir` alive).
    fn test_daemon_config(dir: &std::path::Path) -> DaemonConfig {
        DaemonConfig {
            lifetime_scope: libra_governor_domain::LifetimeScope::LifetimeBounded,
            socket_path: dir.join("d.sock"),
            ledger_path: dir.join("ledger.sqlite3"),
            log_path: dir.join("daemon.log"),
            recon_budget: crate::recon::ReconBudget::default(),
            replan_hysteresis: libra_governor_domain::ReplanHysteresisConfig::default(),
            policy: default_admission_policy(),
            reservation_ttl_secs: 900,
            gateway: None,
            gateway_stats: std::sync::Arc::new(Default::default()),
            gateway_session_header: libra_governor_gateway::proxy::DEFAULT_SESSION_HEADER
                .to_string(),
            extensions: None,
            extension_runtime: OnceLock::new(),

            outcome_authority: None,
            launch_gate: None,
            shared_budget: Default::default(),
            progressive_interval_secs: DEFAULT_PROGRESSIVE_INTERVAL_SECS,
        }
    }

    // ---- gateway run state follows the gateway thread (S11f hardening) ----

    fn gateway_fixture(dir: &std::path::Path) -> (DaemonConfig, std::net::SocketAddr) {
        std::fs::write(
            dir.join(crate::shared_budget_file::SHARED_BUDGET_FILE_NAME),
            r#"{"schema_version":1,"monthly_cap_usd_cents":5000,"time_zone":"UTC",
            "turn_hold_usd_cents":10,"enforcement":"gateway"}"#,
        )
        .unwrap();
        let mut config = test_daemon_config(dir);
        config.shared_budget =
            std::sync::Arc::new(crate::shared_budget::SharedBudgetRuntime::load(dir));
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        config.gateway = Some(libra_governor_gateway::config::GatewayConfig::new(
            addr,
            dir.join(format!("gateway-{}.token", addr.port())),
            libra_governor_gateway::config::GatewayCredentialMode::GovernorHeld {
                credential: libra_governor_gateway::credential::CredentialCommand::new(
                    "/bin/sh",
                    vec![
                        "-c".to_string(),
                        "printf 'fake-test-credential'".to_string(),
                    ],
                ),
            },
        ));
        (config, addr)
    }

    fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !cond() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn admit_denies_gateway_unavailable(ledger: &mut LedgerStore, config: &DaemonConfig) -> bool {
        matches!(
            crate::shared_budget::admit(ledger, &config.shared_budget, "sess-1", None, None, None),
            Ok(libra_governor_protocol::SharedBudgetOutcome::Denied {
                reason: libra_governor_protocol::SharedBudgetDenyReason::GatewayUnavailable,
                ..
            })
        )
    }

    #[test]
    fn a_panic_in_the_gateway_thread_clears_the_running_state() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _addr) = gateway_fixture(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        handle_preflight("fix the bug", dir.path(), "sess-1", &mut ledger, &config).unwrap();
        gateway_fault::arm(&config.log_path);

        let started = begin_gateway(&mut ledger, &config);

        assert!(started.handle.is_some(), "the start itself succeeded");
        wait_for("the panicked gateway thread to clear the state", || {
            config.shared_budget.gateway_run() == crate::shared_budget::GatewayRun::Stopped
        });
        assert!(admit_denies_gateway_unavailable(&mut ledger, &config));
        assert!(!gateway_status(&config).running);
    }

    #[test]
    fn an_old_gateways_exit_does_not_clear_a_newer_gateways_state() {
        let dir = tempfile::tempdir().unwrap();
        let (first_config, first_addr) = gateway_fixture(dir.path());
        let (mut second_config, _second_addr) = gateway_fixture(dir.path());
        second_config.shared_budget = std::sync::Arc::clone(&first_config.shared_budget);
        let mut ledger = LedgerStore::open(&first_config.ledger_path).unwrap();
        handle_preflight(
            "fix the bug",
            dir.path(),
            "sess-1",
            &mut ledger,
            &first_config,
        )
        .unwrap();

        let first = begin_gateway(&mut ledger, &first_config);
        let second = begin_gateway(&mut ledger, &second_config);
        assert!(first.handle.is_some() && second.handle.is_some());

        drop(first);
        // The old gateway has fully stopped once its port can be bound again.
        wait_for("the old gateway to release its port", || {
            std::net::TcpListener::bind(first_addr).is_ok()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));

        assert_eq!(
            second_config.shared_budget.gateway_run(),
            crate::shared_budget::GatewayRun::GovernorHeld
        );
        assert!(!admit_denies_gateway_unavailable(
            &mut ledger,
            &second_config
        ));
        assert!(gateway_status(&second_config).running);
        drop(second);
    }

    fn config_for_doctor_tests(dir: &std::path::Path) -> DaemonConfig {
        test_daemon_config(dir)
    }

    #[test]
    fn a_turn_scoped_daemon_configures_no_lifetime_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_for_doctor_tests(dir.path());
        let bounded = configured_budget(&config).unwrap();
        assert_eq!(
            bounded.ceiling,
            Some(config.policy.resource.hard_ceiling),
            "control: a lifetime-bounded daemon reports its lifetime ceiling"
        );
        assert_eq!(bounded.turn_ceiling, None);

        config.lifetime_scope = libra_governor_domain::LifetimeScope::TurnScoped;
        let scoped = configured_budget(&config).unwrap();
        assert_eq!(scoped.ceiling, None);
        assert_eq!(
            scoped.turn_ceiling,
            config.policy.turn.as_ref().map(|turn| turn.ceiling)
        );
    }

    #[test]
    fn doctor_reports_healthy_state_with_no_config_file_and_matching_schema() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_for_doctor_tests(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();

        let result = handle_doctor(&ledger, &config);

        assert_eq!(result.daemon_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(result.protocol_version, PROTOCOL_VERSION);
        assert!(!result.config_file_present);
        assert!(result.config_file_valid);
        assert!(result.config_file_error.is_none());
        assert!(result.running_config_matches_disk);
        assert_eq!(result.policy_preset, "balanced");
        assert!(!result.gateway_configured);
        assert!(!result.gateway_running);
        assert_eq!(
            result.schema_version_applied,
            libra_governor_ledger::latest_known_version()
        );
        assert!(!result.schema_ahead_of_binary);
        assert!(!result.telemetry_enabled);
    }

    #[test]
    fn doctor_flags_a_malformed_config_file_without_crashing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "{ not json").unwrap();
        let config = config_for_doctor_tests(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();

        let result = handle_doctor(&ledger, &config);

        assert!(result.config_file_present);
        assert!(!result.config_file_valid);
        assert!(result.config_file_error.is_some());
        assert!(
            result.running_config_matches_disk,
            "an invalid file changes nothing about the running config, so there is no drift to report"
        );
    }

    #[test]
    fn doctor_flags_a_config_file_added_under_a_turn_scoped_daemon() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "{}").unwrap();
        let mut config = config_for_doctor_tests(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();

        // Control: a lifetime-bounded daemon is unaffected by an empty file.
        assert!(handle_doctor(&ledger, &config).running_config_matches_disk);

        config.lifetime_scope = libra_governor_domain::LifetimeScope::TurnScoped;
        let result = handle_doctor(&ledger, &config);
        assert!(result.config_file_valid);
        assert_eq!(
            result.lifetime_scope,
            libra_governor_domain::LifetimeScope::TurnScoped
        );
        assert!(
            !result.running_config_matches_disk,
            "a config file added under a turn-scoped daemon must be flagged as stale"
        );
    }

    #[test]
    fn doctor_flags_stale_config_when_disk_preset_disagrees_with_the_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        // The running config (built by config_for_doctor_tests) uses the
        // "balanced" preset; config.json on disk now names a different,
        // valid preset — the classic "edited the file, forgot to restart
        // the daemon" case.
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"policy": {"preset": "deadline_first"}}"#,
        )
        .unwrap();
        let config = config_for_doctor_tests(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();

        let result = handle_doctor(&ledger, &config);

        assert!(result.config_file_present);
        assert!(result.config_file_valid);
        assert_eq!(
            result.policy_preset, "balanced",
            "still reports the running preset"
        );
        assert!(
            !result.running_config_matches_disk,
            "a valid but disagreeing config.json must be flagged as stale"
        );
    }

    /// HORO-1169 dogfood finding: a stale daemon (still running an older
    /// binary) must shut itself down after replying to a client speaking
    /// a *newer* protocol, so the next hook invocation's
    /// `ensure_daemon_connection` spawns a fresh one automatically
    /// instead of leaving every subsequent hook call failing open
    /// forever until a human notices and manually kills the process.
    #[test]
    fn handle_connection_signals_shutdown_for_a_newer_client_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;

        let (client, server) = UnixStream::pair().unwrap();
        let envelope = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION + 1,
            request: Request::Status,
        };
        wire::write_message(&client, &envelope).unwrap();

        let should_shut_down =
            handle_connection(server, &mut ledger, &mut current_task, &config).unwrap();
        assert!(
            should_shut_down,
            "a newer client protocol must signal the accept loop to shut down"
        );

        let reader = BufReader::new(client);
        let response: ResponseEnvelope = wire::read_message(reader).unwrap();
        assert!(matches!(response.response, Response::Error { .. }));
    }

    /// The mirror case: an *older* client than this daemon is a
    /// different, ambiguous situation (unclear which binary should give
    /// way) and must not trigger a shutdown — this is exactly the
    /// existing, unchanged "return an Error and keep serving" behavior.
    #[test]
    fn handle_connection_does_not_shut_down_for_an_older_client_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;

        let (client, server) = UnixStream::pair().unwrap();
        let envelope = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION.saturating_sub(1).max(1),
            request: Request::Status,
        };
        wire::write_message(&client, &envelope).unwrap();

        let should_shut_down =
            handle_connection(server, &mut ledger, &mut current_task, &config).unwrap();
        assert!(
            !should_shut_down,
            "an older client protocol must not shut the daemon down"
        );
    }

    // ------------------------------------------- HORO-1709: Status budget

    fn status_reply(
        ledger: &mut LedgerStore,
        current_task: &mut Option<TaskSummary>,
        config: &DaemonConfig,
    ) -> Box<StatusResult> {
        match dispatch(Request::Status, ledger, current_task, config) {
            Response::Status(result) => result,
            other => panic!("Status must answer with Status, got {other:?}"),
        }
    }

    /// The Idle refinement's central requirement: a daemon with nothing
    /// running must not present a configured ceiling as an active task's
    /// remaining capacity, and must not fabricate a percentage in its
    /// place. So the active-task fields are absent — not zero, not full —
    /// while the ceiling that *would* govern the next task is reported as
    /// its own scope.
    #[test]
    fn an_idle_status_reports_the_configured_ceiling_and_no_task_budget() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;

        let result = status_reply(&mut ledger, &mut current_task, &config);

        assert!(result.current_task.is_none());
        assert!(
            result.task_budget.is_none(),
            "no task means no share, not a full one"
        );
        assert!(
            result.task_budget_amounts.is_none(),
            "no task means no amounts, not zeroes"
        );
        assert_eq!(
            result.configured_budget,
            Some(ConfiguredBudget {
                ceiling: Some(config.policy.resource.hard_ceiling),
                turn_ceiling: None,
            }),
            "the next task's ceiling is a fact an idle daemon knows"
        );
    }

    /// The configured ceiling comes from the policy the daemon is
    /// *running*, which is what the next task will actually get. Pinned
    /// against a non-default value so the assertion cannot pass by
    /// matching a constant.
    #[test]
    fn the_configured_ceiling_is_the_running_policys_not_a_build_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_daemon_config(dir.path());
        let default_ceiling = config.policy.resource.hard_ceiling;
        config.policy.resource.hard_ceiling = ResourceAmount::Tokens(777_000);
        assert_ne!(default_ceiling, config.policy.resource.hard_ceiling);

        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;
        let result = status_reply(&mut ledger, &mut current_task, &config);

        assert_eq!(
            result.configured_budget.unwrap().ceiling,
            Some(ResourceAmount::Tokens(777_000))
        );
    }

    /// HORO-1709 AC 5, end to end through the real dispatch: the share
    /// and the amounts in one reply must be projections of one
    /// observation, so reconstructing either from the other is exact.
    /// Driven through a real preflight so the envelope, its reservation
    /// and its unit all come from the daemon rather than from a fixture.
    #[test]
    fn an_active_status_reports_a_share_and_amounts_that_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;

        let preflight = dispatch(
            Request::Preflight {
                agent_id: None,
                provider: None,
                task_hint: "add a regression test".to_string(),
                cwd: dir.path().to_path_buf(),
                session_id: "sess-h1709".to_string(),
            },
            &mut ledger,
            &mut current_task,
            &config,
        );
        assert!(matches!(preflight, Response::Preflight(_)));
        assert!(current_task.is_some(), "preflight must bind a current task");

        let result = status_reply(&mut ledger, &mut current_task, &config);
        let amounts = result
            .task_budget_amounts
            .expect("an admitted task has an envelope with amounts");

        // The unit is the envelope's own. Every envelope a live daemon
        // writes is denominated in tokens (HORO-1725/HORO-1727); nothing
        // here assumes currency, and this would fail loudly if it did.
        assert_eq!(amounts.kind(), ResourceKind::Tokens);
        assert_eq!(amounts.total(), config.policy.resource.hard_ceiling);

        // used + reserved + remaining == total, in one unit, from one read.
        let reconstructed =
            amounts.used().as_f64() + amounts.reserved().as_f64() + amounts.remaining().value;
        assert!(
            (reconstructed - amounts.total().as_f64()).abs() < 1e-9,
            "amounts must reconcile to the total: {reconstructed} vs {:?}",
            amounts.total()
        );

        // The share and the amounts must be the same observation. This
        // assertion is what a split read would break: classify the
        // transported amounts yourself and you must land on the
        // transported posture, whichever posture that is.
        assert_eq!(
            result.task_budget,
            Some(BudgetPosture::from_snapshot(&amounts)),
            "the posture and the amounts in one reply must describe one instant"
        );
    }

    /// The `Remaining` branch with figures a reader can check: a 150,000
    /// token envelope with 15,000 settled and 45,000 held leaves 90,000,
    /// so the reading must be 0.6 *and* those three amounts — a share
    /// computed one way and amounts fetched another could not both land
    /// here.
    #[test]
    fn a_budget_reading_is_one_set_of_amounts_and_not_a_second_sum() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let task_id = TaskId::new();
        let now = time::OffsetDateTime::now_utc();

        // A zero completion reserve, so the envelope's arithmetic is only
        // the three figures under test. (The reserve has its own test in
        // the protocol crate: it must not move the reported share.)
        let reserve = libra_governor_domain::CompletionReserveEstimate {
            amount: ResourceAmount::Tokens(0),
            basis: libra_governor_domain::CompletionReserveBasis::PolicyTarget,
            fraction: 0.0,
            required_criteria_count: 0,
        };
        ledger
            .insert_task(
                &libra_governor_domain::TaskIdentity {
                    id: task_id,
                    external_ref: None,
                },
                now,
            )
            .unwrap();
        ledger
            .initialize_task_budget(task_id, &config.policy, &reserve, now)
            .unwrap();
        assert_eq!(
            config.policy.resource.hard_ceiling,
            ResourceAmount::Tokens(150_000),
            "this test's figures are a sixth of the default ceiling"
        );

        let hold = |ledger: &mut LedgerStore, amount, key: &str| {
            let outcome = ledger
                .reserve(ReserveRequest {
                    task_id,
                    session_id: "sess-h1709-share",
                    plan_id: None,
                    class: ReservationClass::RequiredWork,
                    amount: ResourceAmount::Tokens(amount),
                    idempotency_key: key,
                    now,
                    ttl_secs: 900,
                })
                .unwrap();
            match outcome {
                ReserveOutcome::Granted(reservation) => reservation,
                other => panic!("a {amount}-token hold must fit this envelope: {other:?}"),
            }
        };

        let spent = hold(&mut ledger, 15_000, "settled");
        ledger
            .settle(spent.id, Some(ResourceAmount::Tokens(15_000)), now)
            .unwrap();
        hold(&mut ledger, 45_000, "held");

        let (posture, amounts, freshness) =
            budget_reading(&ledger, task_id, 900, time::OffsetDateTime::now_utc);
        let amounts = amounts.expect("an initialized envelope has amounts");
        assert!(matches!(
            freshness,
            Some(libra_governor_domain::LedgerFreshness::Fresh { .. })
        ));

        assert_eq!(amounts.kind(), ResourceKind::Tokens);
        assert_eq!(amounts.total(), ResourceAmount::Tokens(150_000));
        assert_eq!(amounts.used(), ResourceAmount::Tokens(15_000));
        assert_eq!(amounts.reserved(), ResourceAmount::Tokens(45_000));
        assert_eq!(amounts.remaining().value, 90_000.0);
        assert_eq!(posture, BudgetPosture::Remaining { fraction_left: 0.6 });
    }

    /// The scopes must be able to disagree without either being wrong: a
    /// task's ceiling is fixed at admission for its whole life, so
    /// editing the running policy afterwards changes what the *next* task
    /// gets and nothing about this one. A reply that collapsed the two
    /// would answer "how much is left" with a setting.
    #[test]
    fn the_task_envelope_and_the_configured_ceiling_are_separate_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let mut current_task = None;

        dispatch(
            Request::Preflight {
                agent_id: None,
                provider: None,
                task_hint: "add a regression test".to_string(),
                cwd: dir.path().to_path_buf(),
                session_id: "sess-h1709-scopes".to_string(),
            },
            &mut ledger,
            &mut current_task,
            &config,
        );
        let admitted_ceiling = status_reply(&mut ledger, &mut current_task, &config)
            .task_budget_amounts
            .expect("an admitted task has an envelope")
            .total();

        // The operator raises the ceiling mid-task.
        config.policy.resource.hard_ceiling = ResourceAmount::Tokens(900_000);
        let result = status_reply(&mut ledger, &mut current_task, &config);

        assert_eq!(
            result
                .task_budget_amounts
                .expect("the running task still has its envelope")
                .total(),
            admitted_ceiling,
            "the limit in force at admission is the limit for the life of the task"
        );
        assert_eq!(
            result.configured_budget.unwrap().ceiling,
            Some(ResourceAmount::Tokens(900_000)),
            "the next task would get the new ceiling"
        );
        assert_ne!(admitted_ceiling, ResourceAmount::Tokens(900_000));
    }

    /// A task with no budget row reports the absence as an absence. Not
    /// an empty snapshot, which a renderer would read as a measured zero.
    #[test]
    fn a_task_without_a_budget_row_has_no_amounts_rather_than_zeroes() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();

        let (posture, amounts, freshness) =
            budget_reading(&ledger, TaskId::new(), 900, time::OffsetDateTime::now_utc);
        assert_eq!(posture, BudgetPosture::NotEstablished);
        assert!(amounts.is_none());
        assert!(
            freshness.is_none(),
            "task_budget_freshness is None exactly when task_budget_amounts is None"
        );
    }

    // --- HORO-1904: budget_reading / Status freshness --------------------

    /// Positive and negative injected-`now` controls (HORO-1904): the
    /// same envelope classifies `Fresh` just inside the threshold and
    /// `Stale` just past it, with posture and amounts identical either
    /// way — staleness must never alter what gets reported, only whether
    /// it is reported as trustworthy.
    #[test]
    fn budget_reading_freshness_is_independent_of_posture_and_amounts() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let task_id = TaskId::new();
        let identity = libra_governor_domain::TaskIdentity {
            id: task_id,
            external_ref: None,
        };
        let written_at = time::OffsetDateTime::now_utc() - time::Duration::hours(3);
        ledger.insert_task(&identity, written_at).unwrap();
        ledger
            .initialize_task_budget(
                task_id,
                &config.policy,
                &libra_governor_domain::completion_reserve_for(
                    &config.policy.quality_floor,
                    None,
                    &config.policy,
                ),
                written_at,
            )
            .unwrap();

        let ttl = config.reservation_ttl_secs;
        let (fresh_posture, fresh_amounts, fresh_freshness) =
            budget_reading(&ledger, task_id, ttl, || {
                written_at + time::Duration::seconds(60)
            });
        let (stale_posture, stale_amounts, stale_freshness) =
            budget_reading(&ledger, task_id, ttl, || {
                written_at + time::Duration::seconds(ttl as i64 + 1)
            });

        assert!(matches!(
            fresh_freshness,
            Some(libra_governor_domain::LedgerFreshness::Fresh { .. })
        ));
        assert!(matches!(
            stale_freshness,
            Some(libra_governor_domain::LedgerFreshness::Stale { .. })
        ));
        assert_eq!(fresh_posture, stale_posture);
        assert_eq!(fresh_amounts, stale_amounts);
    }

    /// The full `Status` round trip (HORO-1904): a budget row written
    /// long enough ago that `now_utc()` classifies it `Stale`, without
    /// any mutation to the underlying reservation. Proves the wire field
    /// is wired end-to-end through `dispatch`, not only through
    /// `budget_reading` in isolation.
    #[test]
    fn status_reports_stale_task_budget_freshness_without_mutating_the_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_daemon_config(dir.path());
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let task_id = TaskId::new();
        let identity = libra_governor_domain::TaskIdentity {
            id: task_id,
            external_ref: None,
        };
        let written_at = time::OffsetDateTime::now_utc()
            - time::Duration::seconds(config.reservation_ttl_secs as i64 + 3_600);
        ledger.insert_task(&identity, written_at).unwrap();
        ledger
            .initialize_task_budget(
                task_id,
                &config.policy,
                &libra_governor_domain::completion_reserve_for(
                    &config.policy.quality_floor,
                    None,
                    &config.policy,
                ),
                written_at,
            )
            .unwrap();
        let ReserveOutcome::Granted(reservation) = ledger
            .reserve(ReserveRequest {
                task_id,
                session_id: "sess-horo-1904-status",
                plan_id: None,
                class: ReservationClass::OptionalWork,
                amount: ResourceAmount::Tokens(10),
                idempotency_key: "key-1",
                now: written_at,
                // Far beyond the staleness threshold, but not due to
                // expire — proving staleness here is reported
                // independent of TTL expiry.
                ttl_secs: 10_000_000,
            })
            .unwrap()
        else {
            panic!("expected Granted");
        };

        // `current_task` is set directly (not via `dispatch(Preflight,
        // ..)`), because a real preflight would itself write a fresh
        // reservation and defeat this fixture's aged timestamp.
        let mut current_task = Some(TaskSummary {
            task_id,
            confidence: libra_governor_domain::Confidence::Low,
            recon_cost_seconds: 0.0,
            plan_id: PlanId::new(),
            remaining_estimate: Estimate::cold_start(),
            replan_state: ReplanState::Stable,
        });

        let result = status_reply(&mut ledger, &mut current_task, &config);
        assert!(matches!(
            result.task_budget_freshness,
            Some(libra_governor_domain::LedgerFreshness::Stale { .. })
        ));

        let reservations = ledger.reservations_for_task(task_id).unwrap();
        assert_eq!(reservations.len(), 1);
        assert_eq!(reservations[0].id, reservation.id);
        assert_eq!(reservations[0].state, ReservationState::Active);
        assert!(ledger
            .expire_stale_reservations(time::OffsetDateTime::now_utc())
            .unwrap()
            .is_empty());
    }
}
