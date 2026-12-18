//! The local monthly shared budget (HORO-2195, ADR-0026 D1/D3): admission,
//! check, post-hoc charge, status and tool-event heartbeat over one
//! `metered:local-budget/monthly-YYYY-MM` pool per zone-local calendar
//! month.
//!
//! # Capacity source
//!
//! The configured monthly cap is the effective capacity, passed to every
//! ledger call as `CapacitySource::LocalConfigured`. Nothing here reads a
//! provider snapshot or quota observation, and nothing calls the snapshot
//! ingest path -- that boundary (HORO-1915, ADR-0023) is unchanged and is
//! guarded by `tests/metered_pool_no_production_feed.rs`. Soft limits are
//! warn-only and never mint capacity.
//!
//! # Pool creation
//!
//! A period's pool is created lazily by the first `Admit` (or the first
//! charge that lands in a period with no pool yet). [`ensure_period_pool`]
//! holds the single production pool-creation call in the daemon outside the
//! launch gate, authorised by founder decision D1 / ADR-0026.
//!
//! # Rollover
//!
//! A hold belongs to the period it was admitted in, and a late settle lands
//! in the hold's own row whatever the clock says. A charge goes to the
//! period of its event time, falling back to the session's latest-hold pool.
//! An `Admit` reuses a lane's active hold only when that hold is in the
//! current period's pool: reusing last month's hold would admit this
//! month's turn without charging this month's cap.
//!
//! # Safe failure (ADR-0026)
//!
//! - No file: nothing is consulted or written ([`SharedBudgetOutcome::NotConfigured`]).
//! - File present but invalid: `Admit` and `Check` deny `config_invalid`.
//! - A pool of a later period than the clock's exists: deny `clock_anomaly`.
//!
//! # Identity
//!
//! The executor key is `(session_id, agent_id | none)`. A missing agent is
//! the session's main executor (`agent_absent`), never a root agent. Empty
//! session ids and the reserved `execution-owner-v1:` prefix are refused.
//! This path does not require a pre-established session; it never invents
//! one.
use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

use libra_governor_domain::{
    calendar_month_bounds, monthly_pool_alias, ChargeSource, ExecutorKind, MeteredPoolKey, PoolId,
    PrincipalId, QuotaUnit, ReservationState, ResourceAmount, ResourceKind, SharedPoolReservation,
    SharedPoolReservationId, LOCAL_BUDGET_OWNER,
};
use libra_governor_gateway::cost::{
    hard_input_upper_bound, settle_amount_for, worst_case_usd_reservation, EnforcementGap,
    SettleFlags,
};
use libra_governor_gateway::usage::ObservedUsage;
use libra_governor_ledger::{
    CapacitySource, EnterpriseOpError, EnterpriseReserveOutcome, ExecutorAttribution, LedgerError,
    LedgerStore, MeteredReserveOutcome, MeteredReserveRequest, SettleWatermark,
    SharedPoolChargeOutcome, SharedPoolChargeRequest, SharedPoolExecutorReport,
    SharedPoolReleaseOutcome, SharedPoolRenewOutcome, SharedPoolReserveRequest,
    SharedPoolSettleOutcome,
};
use libra_governor_protocol::{
    SharedBudgetCheckState, SharedBudgetConfigDrift, SharedBudgetConfigState,
    SharedBudgetConfigView, SharedBudgetDenyReason, SharedBudgetExecutorRow, SharedBudgetOutcome,
    SharedBudgetPeriod, SharedBudgetRefusal, SharedBudgetStatus, SoftLimitScope, SoftLimitWarning,
    SHARED_BUDGET_BASIS, SHARED_BUDGET_ENFORCEMENT_GATEWAY, SHARED_BUDGET_ENFORCEMENT_HOOKS,
    SHARED_BUDGET_GUARANTEE, SHARED_BUDGET_GUARANTEE_GATEWAY, SHARED_BUDGET_SCOPE,
};

use crate::enterprise_budget::{self, Denial, EnterpriseRuntime, Renewal};
use crate::shared_budget_file::{
    ConfigDrift, Enforcement, LoadedSharedBudget, SharedBudgetConfig, SharedBudgetFileState,
    SoftLimits,
};
use crate::usage::codex_priced::price_codex_turn;
use crate::usage::priced::{
    observe_priced, PricedObservation, ReadMode, BUDGET_SCAN_CAP_BYTES, FUTURE_SKEW,
};
use crate::usage::{observe_codex_turn, UsageObservation, UsageUnavailable};

/// How long a turn hold lives without a heartbeat. Each tool event renews
/// it, so only an abandoned turn (a crash, a kill) ever waits this out.
pub const HOLD_TTL_SECS: u64 = 3600;

/// Every local-budget pool id starts with this.
const POOL_PREFIX: &str = "metered:local-budget/monthly-";
/// Holds of this owner, across periods, share this prefix.
const OWNER_POOL_PREFIX: &str = "metered:local-budget/";
const RESERVED_SESSION_PREFIX: &str = "execution-owner-v1:";
/// Reserved prefix of a derived non-Claude budget lane key. A client may
/// never name a session that starts with it (see [`validate_identity`]), so
/// no native session id can collide with a derived key (HORO-2281).
pub const PROVIDER_LANE_PREFIX: &str = "shared-budget-provider-v1:";
/// The provider whose lane keys are the raw session id, byte for byte.
const CLAUDE_PROVIDER: &str = "claude-code";
/// The one other provider the budget derives a lane for.
const CODEX_PROVIDER: &str = "codex";
/// The file whose presence in the state directory enrols Codex in the budget
/// (HORO-2282). Absent, every Codex settlement is `not_configured` and writes
/// nothing. Its contents are never read.
pub const CODEX_MARKER_FILE_NAME: &str = "shared-budget.codex";
/// Most turns one Codex hold is measured over. A hold normally maps 1-3 turns
/// (a re-prompt renews it), but a hold lives an hour and each tool event renews
/// it, so a re-prompt storm could name many more. Each turn is one backward
/// rollout scan of up to `BUDGET_SCAN_CAP_BYTES`, so this bounds the work of
/// one settlement to 16 scans. Past it the first turns are measured and the
/// hold settles at `max(priced_sum, hold)` labelled `scan_cap_reached`.
const MAX_CODEX_HOLD_TURNS: usize = 16;
/// Longest recovery failure line kept in telemetry.
const MAX_RECOVERY_ERROR_LEN: usize = 160;

/// A source of "now". Injectable so rollover and timezone-boundary tests
/// are deterministic without sleeping.
pub trait Clock: Send + Sync {
    fn now(&self) -> OffsetDateTime;
}

/// The wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// A clock a test moves by hand.
pub struct ManualClock(Mutex<OffsetDateTime>);

impl ManualClock {
    pub fn new(now: OffsetDateTime) -> Self {
        Self(Mutex::new(now))
    }

    pub fn set(&self, now: OffsetDateTime) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = now;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the file said when last consulted, and whether that differs from
/// what the daemon read at start.
#[derive(Debug, Clone)]
pub struct EffectiveConfig {
    pub state: SharedBudgetFileState,
    pub changed_since_start: bool,
}

struct Live {
    state: SharedBudgetFileState,
    hash: Option<String>,
    /// `(mtime ns, size)` at the last read; `None` forces a read.
    key: Option<Option<(i128, u64)>>,
}

/// A file modified this recently is re-read even when its stat looks
/// unchanged, because coarse filesystem timestamps can hide a same-size
/// rewrite made within one tick.
const RECENT_MODIFICATION_SECS: u64 = 2;

/// The shared-budget configuration a daemon runs with, plus its clock.
///
/// The file is consulted on every request (a stat; a re-read only when it
/// changed), so a file created, edited, broken or deleted after start takes
/// effect from the next decision, failing closed: an unreadable, partial or
/// invalid file denies `config_invalid`, and a deleted file means the
/// operator removed the budget (`not_configured`).
pub struct SharedBudgetRuntime {
    loaded: LoadedSharedBudget,
    live: Mutex<Live>,
    clock: Arc<dyn Clock>,
    telemetry: Mutex<Telemetry>,
    /// `(size, mtime)` of each subagent file as of its last sweep, keyed
    /// `(session, agent)`. Process memory only: a restart re-checks every
    /// file once, which the delta logic makes harmless.
    sweep_seen: Mutex<std::collections::HashMap<(String, String), (u64, i128)>>,
    /// What the daemon knows about its gateway right now (S11f): see
    /// [`GatewayRun`]. Set by the daemon's gateway start, cleared when the
    /// gateway thread exits or errors. Process memory only. Packed as
    /// `generation << 2 | run`: the generation counts gateway starts so a
    /// stale thread's exit cannot clear a newer gateway's state.
    gateway_run: std::sync::atomic::AtomicU64,
    /// The enterprise authority client, breaker and cached balance
    /// (ADR-0027). Empty until the first request under an `enterprise` block.
    enterprise: EnterpriseRuntime,
}

const RUN_MASK: u64 = 0b11;

fn run_bits(run: GatewayRun) -> u64 {
    match run {
        GatewayRun::Stopped => 0,
        GatewayRun::PassThrough => 1,
        GatewayRun::GovernorHeld => 2,
    }
}

/// Whether, and as what, the daemon's gateway is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayRun {
    /// No gateway runs: none configured, its start failed, or it stopped.
    Stopped,
    /// A gateway runs that passes the caller's credential through; it cannot
    /// meter the shared budget.
    PassThrough,
    /// A `governor_held` gateway runs.
    GovernorHeld,
}

/// At most this many unpriced model ids are remembered for `Status`.
const MAX_UNPRICED_MODELS: usize = 32;
/// Longest model id kept for display.
const MAX_MODEL_DISPLAY_LEN: usize = 96;

/// Settlement telemetry (HORO-2196). Process memory only: it counts since
/// the daemon started. The durable record is the ledger (`usage_known`).
#[derive(Default)]
struct Telemetry {
    unpriced_models: BTreeSet<String>,
    binding_mismatches: u64,
    unverified: u64,
    unmeasured_settlements: u64,
    unmeasured_charges: u64,
    id_less_records: u64,
    foreign_lines: u64,
    sweep_deferred_files: u64,
    future_timestamps: u64,
    /// Codex turns charged after the fact because no hold was mapped to them.
    unadmitted_turns: u64,
    /// Codex recovery steps (an orphan settle or a true-up) that failed and
    /// were left for the lane's next settle.
    codex_recovery_errors: u64,
    /// The newest such failure, one bounded line.
    codex_recovery_last_error: Option<String>,
    /// Sessions that stopped in `enforcement = gateway` mode with no gateway
    /// row in the current pool (S11f). Bounded; opaque ids only.
    unrouted_sessions: BTreeSet<String>,
    /// Gateway holds the startup sweep booked at their reservation (S11f).
    orphans_booked: u64,
}

/// At most this many distinct unrouted sessions are remembered.
const MAX_UNROUTED_SESSIONS: usize = 1024;

/// A model id from a transcript, reduced to a safe, bounded display token:
/// it came from a file any same-user process can write.
fn display_model(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._:-/<>".contains(*c))
        .take(MAX_MODEL_DISPLAY_LEN)
        .collect();
    if cleaned.is_empty() {
        "<unprintable>".to_string()
    } else {
        cleaned
    }
}

impl Default for SharedBudgetRuntime {
    fn default() -> Self {
        Self::absent()
    }
}

impl SharedBudgetRuntime {
    /// No shared-budget file: the budget path is never consulted.
    pub fn absent() -> Self {
        Self::new(LoadedSharedBudget::absent())
    }

    pub fn new(loaded: LoadedSharedBudget) -> Self {
        let live = Live {
            state: loaded.state.clone(),
            hash: loaded.fingerprint.as_ref().map(|f| f.sha256_hex.clone()),
            key: None,
        };
        Self {
            loaded,
            live: Mutex::new(live),
            clock: Arc::new(SystemClock),
            telemetry: Mutex::new(Telemetry::default()),
            sweep_seen: Mutex::new(std::collections::HashMap::new()),
            gateway_run: std::sync::atomic::AtomicU64::new(0),
            enterprise: EnterpriseRuntime::default(),
        }
    }

    /// The enterprise authority state; see [`crate::enterprise_budget`].
    pub fn enterprise(&self) -> &EnterpriseRuntime {
        &self.enterprise
    }

    fn note(&self, f: impl FnOnce(&mut Telemetry)) {
        f(&mut self.telemetry.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn note_unpriced(&self, models: &[String]) {
        self.note(|t| {
            for m in models {
                if t.unpriced_models.len() < MAX_UNPRICED_MODELS {
                    t.unpriced_models.insert(display_model(m));
                }
            }
        });
    }

    /// Reads `<state_dir>/shared-budget.json`.
    pub fn load(state_dir: &std::path::Path) -> Self {
        Self::new(LoadedSharedBudget::load(state_dir))
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Whether the Codex marker file (`<state_dir>/shared-budget.codex`) is
    /// present right now. Stat on every call, so removing the file switches
    /// Codex settlement off from the next request. A runtime with no state
    /// directory is never enrolled; a symlink does not count.
    /// Records the gateway's run state (S11f). The daemon sets it before the
    /// gateway thread starts and the thread clears it when it exits, so a
    /// failed start, a bind error or a later stop all read as `Stopped`.
    pub fn set_gateway_run(&self, run: GatewayRun) {
        let _ = self.update_gateway_run(|cur| Some((cur & !RUN_MASK) | run_bits(run)));
    }

    /// Compare-and-swap loop over the packed run state. `AtomicU64::try_update`
    /// is unstable on the harness's pinned Rust 1.90 and `fetch_update` is
    /// deprecated on newer stable (which CI floats on), so an explicit loop is
    /// the one form that builds warning-free on both. `f` returning `None`
    /// leaves the state untouched.
    fn update_gateway_run(&self, f: impl Fn(u64) -> Option<u64>) -> Result<u64, u64> {
        use std::sync::atomic::Ordering::SeqCst;
        let mut cur = self.gateway_run.load(SeqCst);
        loop {
            let Some(next) = f(cur) else { return Err(cur) };
            match self
                .gateway_run
                .compare_exchange_weak(cur, next, SeqCst, SeqCst)
            {
                Ok(prev) => return Ok(prev),
                Err(seen) => cur = seen,
            }
        }
    }

    /// Starts a new gateway generation in state `run` and returns its token.
    /// [`Self::end_gateway_run`] with that token clears the state only while
    /// no newer gateway has started since.
    pub fn begin_gateway_run(&self, run: GatewayRun) -> u64 {
        let prev = self
            .update_gateway_run(|cur| Some((((cur >> 2) + 1) << 2) | run_bits(run)))
            .unwrap_or_default();
        (prev >> 2) + 1
    }

    /// Marks the gateway `Stopped` if `generation` is still the current one;
    /// returns whether it did.
    pub fn end_gateway_run(&self, generation: u64) -> bool {
        self.update_gateway_run(|cur| (cur >> 2 == generation).then_some(cur & !RUN_MASK))
            .is_ok()
    }

    pub fn gateway_run(&self) -> GatewayRun {
        match self.gateway_run.load(std::sync::atomic::Ordering::SeqCst) & RUN_MASK {
            1 => GatewayRun::PassThrough,
            2 => GatewayRun::GovernorHeld,
            _ => GatewayRun::Stopped,
        }
    }

    pub fn codex_enrolled(&self) -> bool {
        self.loaded
            .path
            .as_ref()
            .and_then(|p| p.parent())
            .is_some_and(|dir| {
                std::fs::symlink_metadata(dir.join(CODEX_MARKER_FILE_NAME))
                    .is_ok_and(|m| m.is_file())
            })
    }

    /// Codex turns booked post-hoc since the daemon started (volatile, like
    /// every settlement counter; the durable record is the ledger row).
    pub fn unadmitted_turns(&self) -> u64 {
        self.telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unadmitted_turns
    }

    /// How many Codex recovery steps failed since the daemon started, and the
    /// newest failure as one bounded line (volatile, like the other counters).
    /// A failed step never fails the `Stop` that ran it; it is retried at the
    /// lane's next settle.
    pub fn codex_recovery_errors(&self) -> (u64, Option<String>) {
        let t = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        (t.codex_recovery_errors, t.codex_recovery_last_error.clone())
    }

    fn note_recovery_error(&self, step: &str, err: &SharedBudgetError) {
        let line: String = format!("codex recovery {step} failed: {err}")
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_RECOVERY_ERROR_LEN)
            .collect();
        self.note(|t| {
            t.codex_recovery_errors += 1;
            t.codex_recovery_last_error = Some(line);
        });
    }

    /// The configuration as read at daemon start.
    pub fn loaded(&self) -> &LoadedSharedBudget {
        &self.loaded
    }

    pub fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    /// The configuration in force right now, re-reading the file if it
    /// changed since the last look.
    pub fn effective(&self) -> EffectiveConfig {
        let start_hash = self.loaded.fingerprint.as_ref().map(|f| &f.sha256_hex);
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = &self.loaded.path {
            let meta = std::fs::metadata(path).ok();
            let key = meta.as_ref().map(|m| {
                use std::os::unix::fs::MetadataExt;
                (
                    i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
                    m.len(),
                )
            });
            let recent = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok().or(Some(std::time::Duration::ZERO)))
                .is_some_and(|age| age.as_secs() < RECENT_MODIFICATION_SECS);
            if live.key != Some(key) || recent {
                let (state, fingerprint) = crate::shared_budget_file::read_current(path);
                live.state = state;
                live.hash = fingerprint.map(|f| f.sha256_hex);
                live.key = Some(key);
            }
        }
        EffectiveConfig {
            changed_since_start: live.state != self.loaded.state
                || live.hash.as_ref() != start_hash,
            state: live.state.clone(),
        }
    }

    /// Whether a shared-budget file is in force (valid or not).
    pub fn is_configured(&self) -> bool {
        !matches!(self.effective().state, SharedBudgetFileState::Absent)
    }
}

/// A failure the handler cannot express as an [`SharedBudgetOutcome`].
#[derive(Debug, thiserror::Error)]
pub enum SharedBudgetError {
    #[error("ledger error: {0}")]
    Ledger(#[from] LedgerError),
    #[error("internal invariant violated: {0}")]
    Internal(&'static str),
    /// A fresh grant could not be answered and releasing it also failed. The
    /// release and the prompt forget are one transaction, so the hold is then
    /// still active and still bound to its prompt (a retry of that prompt
    /// reuses it and it frees its capacity by expiring); only whether the
    /// host saw the grant is unknown.
    #[error(
        "post-grant read failed ({read}); releasing the unstarted hold {} also failed \
         ({cleanup}); the hold stays active and bound to its prompt until it expires",
        .hold.0
    )]
    GrantCleanupFailed {
        hold: libra_governor_domain::SharedPoolReservationId,
        read: Box<LedgerError>,
        cleanup: Box<LedgerError>,
    },
}

fn rfc(t: OffsetDateTime) -> String {
    t.format(&Rfc3339)
        .expect("instants derived from the clock or the ledger always format as RFC 3339")
}

fn principal() -> PrincipalId {
    PrincipalId(LOCAL_BUDGET_OWNER.to_string())
}

/// Length-prefixed component, so concatenated key parts are unambiguous.
fn lp(s: &str) -> String {
    format!("{}:{s}", s.len())
}

/// The idempotency key of a hold. `tag` is `p` for a hold admitted for a
/// host-named prompt and `n` for a nonce. [`settle_turn`] rebuilds the `p`
/// key to recognise a replayed `Stop`, so both sides must use this.
fn hold_key(session_id: &str, agent_id: Option<&str>, tag: &str, id: &str) -> String {
    let agent_part = agent_id.map_or_else(|| "-".to_string(), lp);
    format!("hold:{}|{agent_part}|{tag}{}", lp(session_id), lp(id))
}

/// Longest host prompt id the budget keeps (bytes). A longer one is treated as
/// absent -- never truncated, which could make two ids collide -- so a hostile
/// or broken host cannot grow the per-prompt table with huge keys.
const MAX_PROMPT_ID_BYTES: usize = 256;

fn usable_prompt(prompt_id: Option<&str>) -> Option<&str> {
    prompt_id.filter(|p| !p.trim().is_empty() && p.len() <= MAX_PROMPT_ID_BYTES)
}

fn source(cfg: &SharedBudgetConfig) -> CapacitySource {
    CapacitySource::LocalConfigured {
        cap: cfg.monthly_cap_usd_cents,
    }
}

struct Period {
    start: OffsetDateTime,
    end: OffsetDateTime,
    pool_id: PoolId,
}

fn period_at(cfg: &SharedBudgetConfig, at: OffsetDateTime) -> Result<Period, SharedBudgetError> {
    let (start, end) = calendar_month_bounds(at, &cfg.time_zone);
    let alias = monthly_pool_alias(start, &cfg.time_zone);
    let key = MeteredPoolKey::new(&principal(), &alias)
        .map_err(|_| SharedBudgetError::Internal("monthly pool alias is not a valid slug"))?;
    Ok(Period {
        start,
        end,
        pool_id: key.pool_id(),
    })
}

fn denied(
    reason: SharedBudgetDenyReason,
    remaining: Option<i64>,
    period_end: Option<OffsetDateTime>,
    detail: Option<String>,
) -> SharedBudgetOutcome {
    SharedBudgetOutcome::Denied {
        reason,
        remaining_usd_cents: remaining,
        period_end: period_end.map(rfc),
        detail,
    }
}

/// Validates a client identity and derives the budget lane its holds live
/// on. `Err` is the outcome to return unchanged: a refusal, or `NotConfigured`
/// for a Codex lane unless `codex_enrolled` (the marker file, HORO-2283): then
/// nothing is read, reserved or written for it. Only `Admit` and `Check` pass
/// an enrolled runtime's answer; every other lane-taking entry point passes
/// `false` and so keeps Codex inert.
fn admission_lane(
    session_id: &str,
    agent_id: Option<&str>,
    provider: Option<&str>,
    codex_enrolled: bool,
) -> Result<(ExecutorKind, String), SharedBudgetOutcome> {
    let kind = validate_identity(session_id, agent_id).map_err(refused)?;
    let lane = budget_lane(session_id, provider).map_err(refused)?;
    if provider == Some(CODEX_PROVIDER) && !codex_enrolled {
        return Err(SharedBudgetOutcome::NotConfigured);
    }
    Ok((kind, lane))
}

/// An enterprise denial as the wire outcome. The remaining shown is the
/// authority's last answer, never a number this installation derived.
fn enterprise_denied(
    denial: Denial,
    remaining: Option<i64>,
    period_end: OffsetDateTime,
) -> SharedBudgetOutcome {
    denied(
        denial.reason,
        remaining,
        Some(period_end),
        Some(denial.detail),
    )
}

/// An `Admit` refusal that fails open in the hooks must not stand under an
/// active enterprise block (ADR-0027 item 6, contract section 8): the same
/// condition is a `config_invalid` denial with a fixed, bounded detail, so no
/// Claude turn proceeds without an acknowledged authority hold. With no
/// block, and for Codex, it stays the refusal it always was.
fn refusal_or_denial(
    enterprise_active: bool,
    reason: SharedBudgetRefusal,
    detail: &'static str,
    period_end: OffsetDateTime,
) -> SharedBudgetOutcome {
    if enterprise_active {
        denied(
            SharedBudgetDenyReason::ConfigInvalid,
            None,
            Some(period_end),
            Some(detail.to_string()),
        )
    } else {
        refused(reason)
    }
}

fn refused(reason: SharedBudgetRefusal) -> SharedBudgetOutcome {
    SharedBudgetOutcome::Refused { reason }
}

/// Under an `enterprise` block a Claude lane never gets a `Refused` answer:
/// the hooks fail open on `Refused`, which would start a turn with no
/// authority hold (ADR-0027 item 6, contract section 8). An identity the
/// budget cannot key a hold on is a denial instead, so Admit blocks and
/// Check denies. Without the block, and for any other provider, the outcome
/// is returned unchanged.
fn enterprise_identity_denial(
    state: &SharedBudgetFileState,
    provider: Option<&str>,
    outcome: SharedBudgetOutcome,
) -> SharedBudgetOutcome {
    let enterprise = matches!(state, SharedBudgetFileState::Valid(cfg) if cfg.enterprise.is_some())
        && is_claude_provider(provider);
    match outcome {
        SharedBudgetOutcome::Refused { reason } if enterprise => {
            let code = serde_json::to_string(&reason).unwrap_or_default();
            denied(
                SharedBudgetDenyReason::ConfigInvalid,
                None,
                None,
                Some(format!("identity_invalid:{}", code.trim_matches('"'))),
            )
        }
        other => other,
    }
}

/// What `admit` and `check` both establish before touching the ledger.
struct GateContext {
    kind: ExecutorKind,
    lane: String,
    cfg: SharedBudgetConfig,
    now: OffsetDateTime,
    period: Period,
}

/// Runs the checks `admit` and `check` share: the budget is configured, the
/// identity and lane are valid, and no later pool has superseded the current
/// period. The inner `Err` is the outcome to return unchanged.
fn gate_context(
    rt: &SharedBudgetRuntime,
    ledger: &LedgerStore,
    session_id: &str,
    agent_id: Option<&str>,
    provider: Option<&str>,
) -> Result<Result<GateContext, SharedBudgetOutcome>, SharedBudgetError> {
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(Err(SharedBudgetOutcome::NotConfigured));
    }
    let (kind, lane) = match admission_lane(session_id, agent_id, provider, rt.codex_enrolled()) {
        Ok(admitted) => admitted,
        Err(outcome) => {
            return Ok(Err(enterprise_identity_denial(&state, provider, outcome)));
        }
    };
    let cfg = match configured(&state) {
        Ok(cfg) => cfg,
        Err(outcome) => return Ok(Err(outcome)),
    };
    let now = rt.now();
    let period = period_at(&cfg, now)?;
    if let Some(later) = later_pool(ledger, &period)? {
        return Ok(Err(anomaly(&later, &period)));
    }
    Ok(Ok(GateContext {
        kind,
        lane,
        cfg,
        now,
        period,
    }))
}

/// Either the usable configuration or the outcome that ends the request.
fn configured(state: &SharedBudgetFileState) -> Result<SharedBudgetConfig, SharedBudgetOutcome> {
    match state {
        SharedBudgetFileState::Absent => Err(SharedBudgetOutcome::NotConfigured),
        SharedBudgetFileState::Invalid(reason) => Err(denied(
            SharedBudgetDenyReason::ConfigInvalid,
            None,
            None,
            Some(reason.clone()),
        )),
        SharedBudgetFileState::Valid(cfg) => Ok(cfg.clone()),
    }
}

/// Whether the file in force asks for `enforcement = gateway` (S11). Only a
/// valid file can: an absent or invalid file takes the hooks paths unchanged.
fn gateway_enforced(state: &SharedBudgetFileState) -> bool {
    matches!(state, SharedBudgetFileState::Valid(cfg) if cfg.enforcement == Enforcement::Gateway)
}

/// Whether a request's provider is the Claude Code lane (absent or
/// `"claude-code"`). The Claude settlement and subagent sweep read
/// Claude transcripts and must never run for another provider's request
/// (HORO-2281).
pub fn is_claude_provider(provider: Option<&str>) -> bool {
    matches!(provider, None | Some(CLAUDE_PROVIDER))
}

/// Claude for the sync guarantee label ONLY: absent, `"claude-code"` or
/// `"claude_code"` (the execution-identity spelling). Deliberately separate
/// from [`is_claude_provider`], whose behaviour governs settlement, heartbeat
/// and lane handling and must not change with the label.
fn is_claude_for_guarantee(provider: Option<&str>) -> bool {
    is_claude_provider(provider) || provider == Some("claude_code")
}

/// The sync record's `guarantee` for a task of `provider` finishing now on the
/// budget lane `session_id`: the label the shared-budget status document would
/// emit for the mode that was running, passed through and never upgraded
/// (ADR-0028 D5). Anything not positively established is `unknown`.
///
/// - no shared-budget file: `none` (no shared budget configured);
/// - an invalid file: `unknown`;
/// - the file changed since the daemon started (so the mode in force at admit
///   may not be the one in force now): `unknown`;
/// - hooks enforcement, Claude task: the cooperative label only while the
///   ledger holds an active or settled hooks admission hold for the lane's
///   main executor (a hook admitted it; subagent-only, released and expired
///   holds do not count), else `unknown`; never a hard-cap label. The
///   evidence is lane-level, in any period; it does not prove the final turn
///   was admitted;
/// - gateway enforcement, Claude task: the gateway label only while a
///   `governor_held` gateway runs AND this session has a gateway row in some
///   pool (it was routed through the gateway; any period, so a budget-period
///   rollover between routing and finalize does not erase it), else `unknown`;
/// - any non-Claude (Codex) task: `unknown`; no evidence that its lane was
///   cooperatively admitted for this task is read here.
///
/// `session_id` is the raw lane id. A subagent session that finalizes under a
/// derived lane has no row under the raw id, so it reads `unknown` (fails
/// closed): the evidence is looked up under exactly the id given here.
///
/// The enterprise label `admission-bounded-cooperative-authority-reserved` is
/// mapped by the protocol helper but never produced here: enterprise-registered
/// tasks in hooks mode get the plain cooperative label.
pub fn running_sync_guarantee(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    provider: Option<&str>,
) -> libra_governor_domain::sync_record::SyncGuarantee {
    let effective = rt.effective();
    let claude_task = is_claude_for_guarantee(provider);
    // Only a Claude task in a valid file needs the ledger: did a hook admit
    // it (hooks) or was it routed (gateway)?
    let admitted = match &effective.state {
        SharedBudgetFileState::Valid(cfg) if claude_task => {
            // `None` is the Claude lane (the raw session id), whichever
            // spelling the caller used for the provider.
            client_lane(session_id, None)
                .ok()
                .and_then(|lane| match cfg.enforcement {
                    Enforcement::Hooks => ledger
                        .has_hook_admission_for_session(&principal(), &lane)
                        .ok(),
                    Enforcement::Gateway => ledger
                        .has_gateway_row_for_session_in_any_pool(&principal(), &lane)
                        .ok(),
                })
                .unwrap_or(false)
        }
        _ => false,
    };
    sync_guarantee_for_state(
        &effective.state,
        effective.changed_since_start,
        rt.gateway_run(),
        claude_task,
        admitted,
    )
}

/// Pure mapping behind [`running_sync_guarantee`].
fn sync_guarantee_for_state(
    state: &SharedBudgetFileState,
    changed_since_start: bool,
    gateway: GatewayRun,
    claude_task: bool,
    admitted: bool,
) -> libra_governor_domain::sync_record::SyncGuarantee {
    use libra_governor_domain::sync_record::SyncGuarantee;
    if changed_since_start {
        return SyncGuarantee::Unknown;
    }
    match state {
        SharedBudgetFileState::Absent => SyncGuarantee::None,
        SharedBudgetFileState::Invalid(_) => SyncGuarantee::Unknown,
        SharedBudgetFileState::Valid(_) if !claude_task => SyncGuarantee::Unknown,
        SharedBudgetFileState::Valid(cfg) => match cfg.enforcement {
            Enforcement::Hooks if admitted => {
                libra_governor_protocol::sync_guarantee_for_label(SHARED_BUDGET_GUARANTEE)
            }
            Enforcement::Hooks => SyncGuarantee::Unknown,
            Enforcement::Gateway if gateway == GatewayRun::GovernorHeld && admitted => {
                libra_governor_protocol::sync_guarantee_for_label(SHARED_BUDGET_GUARANTEE_GATEWAY)
            }
            Enforcement::Gateway => SyncGuarantee::Unknown,
        },
    }
}

/// The budget lane session key for a wire `(provider, session_id)`.
///
/// `None` or `"claude-code"` keep the raw session id, so existing rows and
/// every Claude byte are unchanged. `"codex"` gets a derived, reserved-prefix
/// key built from the JSON array `["codex", session_id]`, which is injective
/// in `(provider, session_id)`. Any other provider is refused and never
/// falls back to the Claude lane.
pub fn budget_lane(
    session_id: &str,
    provider: Option<&str>,
) -> Result<String, SharedBudgetRefusal> {
    match provider {
        None | Some(CLAUDE_PROVIDER) => Ok(session_id.to_string()),
        Some(CODEX_PROVIDER) => {
            let tuple = serde_json::to_string(&[CODEX_PROVIDER, session_id])
                .map_err(|_| SharedBudgetRefusal::UnsupportedProvider)?;
            Ok(format!("{PROVIDER_LANE_PREFIX}{tuple}"))
        }
        Some(_) => Err(SharedBudgetRefusal::UnsupportedProvider),
    }
}

fn validate_agent(agent_id: Option<&str>) -> Result<(), SharedBudgetRefusal> {
    match agent_id {
        Some(a) if a.trim().is_empty() => Err(SharedBudgetRefusal::InvalidAgentId),
        _ => Ok(()),
    }
}

/// Validates a client-supplied session id and derives the lane key its holds
/// live on. The one door from a wire `(provider, session_id)` to the
/// lane-taking functions, which take the returned key as-is (HORO-2282).
pub fn client_lane(
    session_id: &str,
    provider: Option<&str>,
) -> Result<String, SharedBudgetRefusal> {
    validate_identity(session_id, None)?;
    budget_lane(session_id, provider)
}

/// What the lane-taking functions check on a key their caller already
/// derived: only that there is one. The reserved prefix is rightly present
/// on a derived key, so it is refused for *client* ids by
/// [`validate_identity`] and never here.
fn validate_lane_key(lane: &str) -> Result<(), SharedBudgetRefusal> {
    if lane.trim().is_empty() {
        return Err(SharedBudgetRefusal::EmptySessionId);
    }
    Ok(())
}

fn validate_identity(
    session_id: &str,
    agent_id: Option<&str>,
) -> Result<ExecutorKind, SharedBudgetRefusal> {
    if session_id.trim().is_empty() {
        return Err(SharedBudgetRefusal::EmptySessionId);
    }
    if session_id.trim_start().starts_with(RESERVED_SESSION_PREFIX)
        || session_id.trim_start().starts_with(PROVIDER_LANE_PREFIX)
    {
        return Err(SharedBudgetRefusal::ReservedSessionScope);
    }
    match agent_id {
        Some(a) if a.trim().is_empty() => Err(SharedBudgetRefusal::InvalidAgentId),
        Some(_) => Ok(ExecutorKind::Agent),
        None => Ok(ExecutorKind::AgentAbsent),
    }
}

/// The latest existing local-budget pool, when it is of a later period
/// than `current`.
fn later_pool(ledger: &LedgerStore, current: &Period) -> Result<Option<PoolId>, SharedBudgetError> {
    Ok(ledger
        .shared_pool_ids_with_prefix(POOL_PREFIX)?
        .into_iter()
        .rfind(|p| p.0 > current.pool_id.0))
}

fn anomaly(later: &PoolId, current: &Period) -> SharedBudgetOutcome {
    denied(
        SharedBudgetDenyReason::ClockAnomaly,
        None,
        Some(current.end),
        Some(format!(
            "pool {} is of a later period than the current {}",
            later.0, current.pool_id.0
        )),
    )
}

/// The only place a daemon-side local-budget pool is created. Idempotent;
/// the capacity recorded at first creation is informational only, because
/// every ledger call here passes the configured cap as the effective one.
fn ensure_period_pool(
    ledger: &mut LedgerStore,
    pool_id: &PoolId,
    cfg: &SharedBudgetConfig,
    now: OffsetDateTime,
) -> Result<(), SharedBudgetError> {
    ledger.ensure_pool(
        pool_id,
        &QuotaUnit::UsdCents,
        cfg.monthly_cap_usd_cents,
        now,
    )?;
    Ok(())
}

fn attribution_for(agent_id: Option<&str>, charge_source: ChargeSource) -> ExecutorAttribution<'_> {
    match agent_id {
        Some(a) => ExecutorAttribution::agent(a, Some(charge_source)),
        None => ExecutorAttribution::main_executor(Some(charge_source)),
    }
}

fn remaining_of(
    ledger: &LedgerStore,
    pool_id: &PoolId,
    cfg: &SharedBudgetConfig,
    now: OffsetDateTime,
) -> Result<i64, SharedBudgetError> {
    Ok(
        match ledger.pool_admission_for(pool_id, now, source(cfg))? {
            Some(a) => a.remaining(),
            // No pool yet: nothing has been spent or held.
            None => i64::try_from(cfg.monthly_cap_usd_cents).unwrap_or(i64::MAX),
        },
    )
}

/// Soft-limit warnings from an executor report. `focus` limits them to one
/// session and lane (an `Admit` reports only about its own executor);
/// `None` reports every executor (`Status`).
fn soft_warnings(
    report: &SharedPoolExecutorReport,
    soft: &SoftLimits,
    focus: Option<(&str, Option<&str>, ExecutorKind)>,
) -> Vec<SoftLimitWarning> {
    let mut out = Vec::new();
    if let Some(threshold) = soft.per_session_usd_cents {
        let mut sessions: Vec<&str> = report
            .executors
            .iter()
            .map(|e| e.session_id.as_str())
            .collect();
        sessions.sort_unstable();
        sessions.dedup();
        for session in sessions {
            if focus.is_some_and(|(s, _, _)| s != session) {
                continue;
            }
            let total: u64 = report
                .executors
                .iter()
                .filter(|e| e.session_id == session)
                .map(|e| e.used.saturating_add(e.reserved))
                .fold(0, u64::saturating_add);
            if total >= threshold {
                out.push(SoftLimitWarning {
                    scope: SoftLimitScope::PerSession,
                    session_id: session.to_string(),
                    agent_id: None,
                    used_plus_reserved_usd_cents: total,
                    threshold_usd_cents: threshold,
                });
            }
        }
    }
    if let Some(threshold) = soft.per_agent_usd_cents {
        for e in &report.executors {
            if e.executor_kind != ExecutorKind::Agent || e.agent_id.is_none() {
                continue;
            }
            if let Some((session, agent, kind)) = focus {
                if e.session_id != session
                    || e.agent_id.as_deref() != agent
                    || e.executor_kind != kind
                {
                    continue;
                }
            }
            let total = e.used.saturating_add(e.reserved);
            if total >= threshold {
                out.push(SoftLimitWarning {
                    scope: SoftLimitScope::PerAgent,
                    session_id: e.session_id.clone(),
                    agent_id: e.agent_id.clone(),
                    used_plus_reserved_usd_cents: total,
                    threshold_usd_cents: threshold,
                });
            }
        }
    }
    out
}

fn allowed(
    ledger: &mut LedgerStore,
    cfg: &SharedBudgetConfig,
    period: &Period,
    hold: &SharedPoolReservation,
    reused: bool,
    now: OffsetDateTime,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let executor_kind = hold.executor_kind.ok_or(SharedBudgetError::Internal(
        "a granted hold has no executor kind",
    ))?;
    // The hold is already granted. Nothing after this point may strand it:
    // warnings are best-effort, and if even the remaining figure cannot be
    // read, a hold this call just created is released before the error.
    let remaining = match remaining_of(ledger, &hold.pool_id, cfg, now) {
        Ok(remaining) => remaining,
        Err(SharedBudgetError::Ledger(read)) if !reused => {
            // The turn never started. Release and forget the prompt in one
            // transaction so the host's retry is neither refused as a replay
            // nor left bound to a released hold; if that fails nothing changed
            // and the unknown is reported, not discarded.
            return Err(
                match ledger.release_and_forget_unstarted_shared(hold.id, now) {
                    Ok(_) => SharedBudgetError::Ledger(read),
                    Err(cleanup) => SharedBudgetError::GrantCleanupFailed {
                        hold: hold.id,
                        read: Box::new(read),
                        cleanup: Box::new(cleanup),
                    },
                },
            );
        }
        Err(e) => return Err(e),
    };
    let (warnings, warnings_unavailable) = if cfg.soft_limits == SoftLimits::default() {
        (Vec::new(), false)
    } else {
        match ledger.shared_pool_executor_usage(&hold.pool_id) {
            Ok(report) => (
                soft_warnings(
                    &report,
                    &cfg.soft_limits,
                    Some((&hold.session_id, hold.agent_id.as_deref(), executor_kind)),
                ),
                false,
            ),
            Err(_) => (Vec::new(), true),
        }
    };
    Ok(SharedBudgetOutcome::Allowed {
        reservation_id: hold.id,
        pool_id: hold.pool_id.0.clone(),
        hold_usd_cents: hold.amount,
        hold_reused: reused,
        executor_kind,
        remaining_usd_cents: remaining,
        period_end: rfc(period.end),
        warnings,
        warnings_unavailable,
    })
}

/// Handles `SharedBudgetRequest::Admit`. Under `enforcement = "gateway"` a
/// prompt with no running `governor_held` gateway ([`GatewayRun`]) is denied
/// `gateway_unavailable` (after the file, identity and clock checks), because
/// the hooks book nothing and nothing else would meter the spend.
pub fn admit(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    agent_id: Option<&str>,
    prompt_id: Option<&str>,
    provider: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let prompt_id = usable_prompt(prompt_id);
    let GateContext {
        kind,
        lane,
        cfg,
        now,
        period,
    } = match gate_context(rt, ledger, session_id, agent_id, provider)? {
        Ok(context) => context,
        Err(outcome) => return Ok(outcome),
    };
    let session_id = lane.as_str();
    let cfg = &cfg;
    // `enforcement = gateway` (S11f): the gateway reserves every request, so a
    // Claude prompt reserves nothing. The answer is read-only (no pool, no
    // sweep), because a whole turn hold on top of the per-request rows would
    // be counted twice. Codex lanes keep hooks semantics: the gateway never
    // sees Codex traffic.
    if cfg.enforcement == Enforcement::Gateway && is_claude_provider(provider) {
        let remaining = remaining_of(ledger, &period.pool_id, cfg, now)?;
        if rt.gateway_run() != GatewayRun::GovernorHeld {
            return Ok(denied(
                SharedBudgetDenyReason::GatewayUnavailable,
                Some(remaining),
                Some(period.end),
                Some("enforcement=gateway needs a running governor_held gateway".to_string()),
            ));
        }
        // A hold admitted before a flip to gateway mode is still live and
        // still settles by transcript; its lane is not denied.
        let has_preflip_hold = ledger
            .active_shared_hold_for_lane(
                &period.pool_id,
                &principal(),
                session_id,
                agent_id,
                kind,
                now,
            )?
            .is_some();
        let needed = i64::try_from(cfg.turn_hold_usd_cents).unwrap_or(i64::MAX);
        if !has_preflip_hold && remaining < needed {
            return Ok(denied(
                SharedBudgetDenyReason::CapExhausted,
                Some(remaining),
                Some(period.end),
                None,
            ));
        }
        return Ok(SharedBudgetOutcome::GatewayMetered {
            remaining_usd_cents: remaining,
            period_end: rfc(period.end),
        });
    }
    // ADR-0027: under an `enterprise` block a Claude lane also needs the
    // authority's grant. Codex lanes keep the local path (R5: Codex is not
    // gated by the enterprise budget).
    if cfg.enterprise.is_none() {
        // A block removed while the daemon runs: switch the ledger mode off
        // (once) so the final charge tag is made.
        enterprise_budget::ensure_mode_off(rt, ledger, now)?;
    }
    let mut enterprise = None;
    if let Some(selector) = cfg
        .enterprise
        .as_ref()
        .filter(|_| is_claude_provider(provider))
    {
        match enterprise_budget::prepare_for_admit(rt, ledger, selector)? {
            Ok(guard) => enterprise = Some(guard),
            Err(denial) => return Ok(enterprise_denied(denial, None, period.end)),
        }
    }
    let local_ceiling = enterprise.is_some().then(|| "local_ceiling".to_string());
    ensure_period_pool(ledger, &period.pool_id, cfg, now)?;
    ledger.expire_stale_shared_pool_reservations(now)?;

    let live_hold = ledger.active_shared_hold_for_lane(
        &period.pool_id,
        &principal(),
        session_id,
        agent_id,
        kind,
        now,
    )?;
    // A main-lane prompt id names one turn. When a hold already accepted it
    // and that hold is not the lane's live one, this Admit is a delayed
    // replay: renewing or reserving would rebind the prompt to a later hold,
    // so its stale Stop would then settle a turn that never ran (HORO-2250).
    // Refuse without writing; a retry against the still-live hold falls
    // through and stays idempotent.
    if let Some(p) = prompt_id
        .filter(|p| !p.trim().is_empty())
        .filter(|_| agent_id.is_none())
    {
        if let Some(accepted) = ledger.hold_for_prompt(&principal(), session_id, p)? {
            if live_hold.as_ref().is_none_or(|h| h.id != accepted) {
                return Ok(refusal_or_denial(
                    enterprise.is_some(),
                    SharedBudgetRefusal::KeyConflict,
                    "prompt_replay",
                    period.end,
                ));
            }
        }
    }

    // One active hold per lane: a re-prompt (Stop does not fire on
    // interrupt) renews the existing hold instead of reserving again.
    if let Some(existing) = live_hold {
        // The prompt joins the hold's accepted set in the renewal's own
        // transaction (HORO-2250). A renewal drops the idempotency key, so
        // without this a replayed Stop for the renewed prompt is unknown.
        // Main lane only: a subagent's Admit may carry the parent's prompt id
        // and must not take over its mapping.
        let renewing = prompt_id
            .filter(|p| !p.trim().is_empty())
            .filter(|_| agent_id.is_none());
        // A renewal that names a prompt this hold has not accepted starts
        // another turn (Stop does not fire on interrupt, so the hold is
        // still live). A fresh reservation would have needed the pool to
        // cover a whole hold with this one not counted; apply the same test
        // so an interrupted turn cannot bypass the cap once other sessions
        // have overdrawn the pool. Without a prompt id a retry cannot be
        // told from a new turn, so it keeps the idempotent behaviour
        // ("a lower cap never revokes existing holds", ADR-0026).
        let new_turn = match renewing {
            Some(p) => ledger.hold_for_prompt(&principal(), session_id, p)? != Some(existing.id),
            None => false,
        };
        if new_turn {
            let remaining = remaining_of(ledger, &period.pool_id, cfg, now)?;
            let held = i64::try_from(existing.amount).unwrap_or(i64::MAX);
            let needed = i64::try_from(cfg.turn_hold_usd_cents).unwrap_or(i64::MAX);
            if remaining.saturating_add(held) < needed {
                return Ok(denied(
                    SharedBudgetDenyReason::CapExhausted,
                    Some(remaining),
                    Some(period.end),
                    local_ceiling,
                ));
            }
        }
        // A hold the authority has not acknowledged, or whose lease lapsed,
        // is never reused: it is retired and a fresh reserve follows.
        let mut reusable = true;
        if let Some(guard) = enterprise.as_mut() {
            match enterprise_budget::renewal_decision(
                enterprise_budget::active_mut(guard),
                ledger,
                &existing,
                new_turn,
                cfg.turn_hold_usd_cents,
            )? {
                Renewal::Reuse => {}
                Renewal::ReleaseAndReserve => {
                    // An open circuit denies while the old hold is still
                    // untouched, so an in-flight turn keeps its admission.
                    let active = enterprise_budget::active_ref(guard);
                    if let Err(denial) = enterprise_budget::precheck_circuit(active) {
                        let remaining = enterprise_budget::cached_remaining(active);
                        return Ok(enterprise_denied(denial, remaining, period.end));
                    }
                    // The hold carried turns: it is expired with its prompts
                    // kept, never released and forgotten (that would refund
                    // spend the authority must still count).
                    enterprise_budget::retire_hold(ledger, &existing, now)?;
                    reusable = false;
                }
                Renewal::Deny(denial) => {
                    let remaining =
                        enterprise_budget::cached_remaining(enterprise_budget::active_ref(guard));
                    return Ok(enterprise_denied(denial, remaining, period.end));
                }
            }
        }
        if reusable {
            if let SharedPoolRenewOutcome::Renewed(renewed) = ledger.renew_shared_for_prompt(
                existing.id,
                &principal(),
                session_id,
                now,
                HOLD_TTL_SECS,
                renewing,
            )? {
                return allowed(ledger, cfg, &period, &renewed, true, now);
            }
        }
    }

    let prompt_key = |tag: &str, id: &str| hold_key(session_id, agent_id, tag, id);
    let mut key = match prompt_id.filter(|p| !p.trim().is_empty()) {
        Some(p) => prompt_key("p", p),
        None => prompt_key("n", &Uuid::new_v4().to_string()),
    };
    // At most one retry: the first key may name a hold that already
    // finished. A main-lane prompt id never reaches here in that case (the
    // check above refuses it); this covers subagent lanes and holds admitted
    // before migration 0024, where a finished key means a new turn.
    let main_prompt = prompt_id
        .filter(|p| !p.trim().is_empty())
        .filter(|_| agent_id.is_none());
    // An open circuit denies before anything is held or journalled.
    if let Some(guard) = enterprise.as_ref() {
        if let Err(denial) =
            enterprise_budget::precheck_circuit(enterprise_budget::active_ref(guard))
        {
            let remaining =
                enterprise_budget::cached_remaining(enterprise_budget::active_ref(guard));
            return Ok(enterprise_denied(denial, remaining, period.end));
        }
    }
    for attempt in 0..2 {
        let request = MeteredReserveRequest {
            base: SharedPoolReserveRequest {
                pool_id: &period.pool_id,
                principal_id: &principal(),
                session_id,
                amount: cfg.turn_hold_usd_cents,
                unit: &QuotaUnit::UsdCents,
                idempotency_key: &key,
                now,
                ttl_secs: HOLD_TTL_SECS,
                attribution: attribution_for(agent_id, ChargeSource::TurnHold),
            },
            session_cap: None,
            capacity_source: source(cfg),
        };
        // Under the block the local hold and its `pending` reserve op are
        // one transaction (a hold without an op row cannot exist).
        let reserved = match enterprise.as_ref() {
            None => ledger
                .reserve_shared_metered_for_prompt(request, main_prompt)
                .map(|outcome| (outcome, None)),
            Some(guard) => {
                let active = enterprise_budget::active_ref(guard);
                let request_id = enterprise_budget::new_request_id(active);
                match ledger.reserve_shared_with_enterprise_op(
                    request,
                    main_prompt,
                    &active.installation_id,
                    &request_id,
                ) {
                    Ok(EnterpriseReserveOutcome::Granted { reservation, op }) => {
                        Ok((MeteredReserveOutcome::Granted(reservation), Some(*op)))
                    }
                    Ok(EnterpriseReserveOutcome::NotGranted(outcome)) => Ok((outcome, None)),
                    Err(EnterpriseOpError::Ledger(e)) => Err(e),
                    Err(_) => {
                        return Err(SharedBudgetError::Internal(
                            "the enterprise op journal refused a reserve",
                        ))
                    }
                }
            }
        };
        let (outcome, journalled) = match reserved {
            Ok(o) => o,
            Err(LedgerError::QuotaUnitMismatch { .. }) => {
                return Ok(refusal_or_denial(
                    enterprise.is_some(),
                    SharedBudgetRefusal::PoolUnitMismatch,
                    "pool_unit_mismatch",
                    period.end,
                ))
            }
            Err(LedgerError::SharedPoolKeyConflict) => {
                return Ok(refusal_or_denial(
                    enterprise.is_some(),
                    SharedBudgetRefusal::KeyConflict,
                    "pool_key_conflict",
                    period.end,
                ))
            }
            Err(e) => return Err(e.into()),
        };
        match outcome {
            MeteredReserveOutcome::Granted(hold) => {
                if let (Some(op), Some(guard)) = (journalled.as_ref(), enterprise.as_mut()) {
                    let active = enterprise_budget::active_mut(guard);
                    if let Err(denial) =
                        enterprise_budget::authority_reserve(active, ledger, &hold, op, now)?
                    {
                        let remaining = enterprise_budget::cached_remaining(active);
                        return Ok(enterprise_denied(denial, remaining, period.end));
                    }
                }
                return allowed(ledger, cfg, &period, &hold, false, now);
            }
            MeteredReserveOutcome::AlreadyGranted(hold) => {
                let live = hold.state == libra_governor_domain::ReservationState::Active
                    && hold.expires_at > now
                    && hold.session_id == session_id
                    && hold.agent_id.as_deref() == agent_id;
                if live {
                    return allowed(ledger, cfg, &period, &hold, true, now);
                }
                if attempt == 0 {
                    key = prompt_key("n", &Uuid::new_v4().to_string());
                    continue;
                }
                return Err(SharedBudgetError::Internal(
                    "a fresh idempotency key named an existing hold",
                ));
            }
            MeteredReserveOutcome::Insufficient { admission, .. } => {
                return Ok(denied(
                    SharedBudgetDenyReason::CapExhausted,
                    Some(admission.remaining()),
                    Some(period.end),
                    local_ceiling,
                ))
            }
            MeteredReserveOutcome::NoPool => {
                return Err(SharedBudgetError::Internal(
                    "pool missing right after creation",
                ))
            }
            MeteredReserveOutcome::SnapshotUnusable(_)
            | MeteredReserveOutcome::SessionCapExceeded { .. } => {
                return Err(SharedBudgetError::Internal(
                    "a locally configured cap consulted a provider snapshot or session cap",
                ))
            }
        }
    }
    Err(SharedBudgetError::Internal("admit retry loop exhausted"))
}

/// Handles `SharedBudgetRequest::Check`. A read: it never creates a pool,
/// reserves, or sweeps.
pub fn check(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    agent_id: Option<&str>,
    provider: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let GateContext {
        kind,
        lane,
        cfg,
        now,
        period,
    } = match gate_context(rt, ledger, session_id, agent_id, provider)? {
        Ok(context) => context,
        Err(outcome) => return Ok(outcome),
    };
    let session_id = lane.as_str();
    let cfg = &cfg;
    let remaining = remaining_of(ledger, &period.pool_id, cfg, now)?;
    // `enforcement = gateway` (S11f): a tool call mid-turn must not be denied
    // on the turn-hold test. No hold backs the turn, so the test would wedge
    // an admitted turn once other requests shrink `remaining`; the gateway
    // meters and refuses each request itself. An invalid file, a clock
    // anomaly and an absent file were handled above.
    if cfg.enforcement == Enforcement::Gateway && is_claude_provider(provider) {
        // Available only while a governor_held gateway actually runs;
        // otherwise nothing meters the call, so deny as Admit does.
        if rt.gateway_run() != GatewayRun::GovernorHeld {
            return Ok(denied(
                SharedBudgetDenyReason::GatewayUnavailable,
                Some(remaining),
                Some(period.end),
                Some("enforcement=gateway needs a running governor_held gateway".to_string()),
            ));
        }
        return Ok(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Available,
            remaining_usd_cents: remaining,
            period_end: rfc(period.end),
        });
    }
    let lane_hold = ledger.active_shared_hold_for_lane(
        &period.pool_id,
        &principal(),
        session_id,
        agent_id,
        kind,
        now,
    )?;
    // ADR-0027: under the block a lane is admitted only by a live hold the
    // authority acknowledged. There is no local-only admit, even when the
    // authority is healthy; the daemon-unreachable hook rule only continues
    // a turn that was already admitted.
    if let Some(selector) = cfg
        .enterprise
        .as_ref()
        .filter(|_| is_claude_provider(provider))
    {
        let guard = match enterprise_budget::prepare_for_check(rt, selector) {
            Ok(guard) => guard,
            Err(denial) => return Ok(enterprise_denied(denial, None, period.end)),
        };
        let active = enterprise_budget::active_ref(&guard);
        if !enterprise_budget::lane_hold_is_acked(active, ledger, lane_hold.as_ref())? {
            let shown = enterprise_budget::cached_remaining(active);
            return Ok(enterprise_denied(
                Denial::no_acked_hold(),
                shown,
                period.end,
            ));
        }
        return Ok(SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Admitted,
            remaining_usd_cents: remaining,
            period_end: rfc(period.end),
        });
    }
    let state = if lane_hold.is_some() {
        SharedBudgetCheckState::Admitted
    } else if remaining < i64::try_from(cfg.turn_hold_usd_cents).unwrap_or(i64::MAX) {
        SharedBudgetCheckState::Exhausted
    } else {
        SharedBudgetCheckState::Available
    };
    Ok(SharedBudgetOutcome::Checked {
        state,
        remaining_usd_cents: remaining,
        period_end: rfc(period.end),
    })
}

/// Years outside this window are refused as event times: the calendar
/// arithmetic is only specified for real clocks.
const EVENT_YEARS: std::ops::RangeInclusive<i32> = 2000..=2200;

/// Handles `SharedBudgetRequest::ChargeAgent` for a client-supplied
/// `(provider, session_id)`. A Codex lane stays inert (HORO-2282).
#[allow(clippy::too_many_arguments)]
pub fn charge(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    agent_id: Option<&str>,
    amount_usd_cents: u64,
    idempotency_key: &str,
    charge_source: ChargeSource,
    event_time: Option<&str>,
    provider: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(SharedBudgetOutcome::NotConfigured);
    }
    let lane = match admission_lane(session_id, agent_id, provider, false) {
        Ok((_, lane)) => lane,
        Err(outcome) => return Ok(outcome),
    };
    // `enforcement = gateway` (S11f): the gateway is the only writer of
    // spend for Claude lanes, and no hook sends this request.
    if is_claude_provider(provider) && gateway_enforced(&state) {
        return Ok(refused(SharedBudgetRefusal::GatewayMetered));
    }
    charge_on_lane(
        ledger,
        rt,
        &lane,
        agent_id,
        amount_usd_cents,
        idempotency_key,
        charge_source,
        event_time,
    )
}

/// [`charge`] on an already-derived lane key, which is not re-validated as a
/// client identity. `agent_id` is still a client value and is checked.
#[allow(clippy::too_many_arguments)]
pub fn charge_on_lane(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    agent_id: Option<&str>,
    amount_usd_cents: u64,
    idempotency_key: &str,
    charge_source: ChargeSource,
    event_time: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(SharedBudgetOutcome::NotConfigured);
    }
    // Same precedence as before the split: identity, amount, key.
    if let Err(reason) = validate_lane_key(session_id).and_then(|()| validate_agent(agent_id)) {
        return Ok(refused(reason));
    }
    if amount_usd_cents == 0 || i64::try_from(amount_usd_cents).is_err() {
        return Ok(refused(SharedBudgetRefusal::InvalidAmount));
    }
    if idempotency_key.trim().is_empty() {
        return Ok(refused(SharedBudgetRefusal::InvalidIdempotencyKey));
    }
    let key = format!("charge:{}|{}", lp(session_id), lp(idempotency_key));
    book_charge(
        ledger,
        rt,
        &state,
        BookedCharge {
            session_id,
            agent_id,
            amount_usd_cents,
            key: &key,
            charge_source,
            event_time,
            usage_known: true,
            watermark: None,
        },
    )
}

/// One post-hoc charge, ready to book.
struct BookedCharge<'a> {
    session_id: &'a str,
    agent_id: Option<&'a str>,
    amount_usd_cents: u64,
    /// The complete ledger idempotency key.
    key: &'a str,
    charge_source: ChargeSource,
    event_time: Option<&'a str>,
    /// False for a conservative placeholder (an unmeasured subagent).
    usage_known: bool,
    /// Written in the same ledger transaction as the row (a tail charge).
    watermark: Option<&'a SettleWatermark>,
}

/// A measured settlement above this is not a plausible single turn: it is a
/// corrupt or forged transcript. The bound is `book_charge`'s ten months of
/// budget, but never below an absolute floor, so a small monthly cap cannot
/// make a real, expensive turn look implausible and hide genuine overspend.
/// Under the bound the measured cost is recorded in full (overruns included);
/// over it the measurement is neither booked nor clipped: the turn settles at
/// its hold, flagged unmeasured with [`IMPLAUSIBLE_USAGE_REASON`]. The Claude
/// watermark advances past the skipped window so later turns are measured
/// again; the skipped lines are recorded as not believed, never as spend
/// (HORO-2350).
const IMPLAUSIBLE_USAGE_REASON: &str = "usage_implausible";
const PLAUSIBLE_TURN_FLOOR_USD_CENTS: u64 = 100_000;

fn settlement_ceiling_usd_cents(monthly_cap_usd_cents: u64) -> u64 {
    monthly_cap_usd_cents
        .saturating_mul(10)
        .max(PLAUSIBLE_TURN_FLOOR_USD_CENTS)
}

/// A figure equal to the ceiling is booked in full; only a strictly larger one
/// is treated as implausible.
fn exceeds_settlement_ceiling(cents: u64, ceiling: u64) -> bool {
    cents > ceiling
}

/// `true` (and one content-free line in `<state dir>/daemon.log`, written
/// through the daemon's own best-effort logger, so the amount that was not
/// booked can be audited later) when `cents` is not a plausible single turn.
fn implausible_measurement(
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    cents: Option<u64>,
) -> bool {
    let (SharedBudgetFileState::Valid(cfg), Some(cents)) = (state, cents) else {
        return false;
    };
    let ceiling = settlement_ceiling_usd_cents(cfg.monthly_cap_usd_cents);
    if !exceeds_settlement_ceiling(cents, ceiling) {
        return false;
    }
    if let Some(dir) = rt.loaded.path.as_deref().and_then(std::path::Path::parent) {
        crate::log::append_line(
            &dir.join("daemon.log"),
            &format!(
                "shared-budget: measured usage of {cents} USD cents exceeds the plausible \
single-turn bound of {ceiling}; the turn was settled at its hold, unmeasured \
({IMPLAUSIBLE_USAGE_REASON})"
            ),
        );
    }
    true
}

#[cfg(test)]
mod settlement_ceiling_tests {
    use super::*;

    #[test]
    fn the_ceiling_is_ten_months_of_budget_with_an_absolute_floor() {
        assert_eq!(settlement_ceiling_usd_cents(100_000), 1_000_000);
        // A $5 cap would otherwise call any turn over $50 implausible.
        assert_eq!(
            settlement_ceiling_usd_cents(500),
            PLAUSIBLE_TURN_FLOOR_USD_CENTS
        );
        assert_eq!(settlement_ceiling_usd_cents(u64::MAX), u64::MAX);
    }

    /// HORO-2350 review: a figure exactly at the ceiling is recorded in full
    /// and the first cent above it is not, for a cap whose ceiling is ten
    /// months of budget and for one where the absolute floor applies.
    #[test]
    fn the_ceiling_itself_is_booked_and_one_cent_above_it_is_not() {
        for cap in [100_000, 500] {
            let ceiling = settlement_ceiling_usd_cents(cap);
            assert!(!exceeds_settlement_ceiling(ceiling, ceiling), "cap {cap}");
            assert!(
                exceeds_settlement_ceiling(ceiling + 1, ceiling),
                "cap {cap}"
            );
            assert!(!exceeds_settlement_ceiling(0, ceiling), "cap {cap}");
        }
        assert_eq!(settlement_ceiling_usd_cents(100_000), 1_000_000);
        assert_eq!(settlement_ceiling_usd_cents(500), 100_000);
    }
}

/// Validates and books `charge` into the right period's pool. The single
/// write path for `ChargeAgent` and `ChargeAgentTranscript`.
fn book_charge(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    charge: BookedCharge<'_>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let BookedCharge {
        session_id,
        agent_id,
        amount_usd_cents,
        key,
        charge_source,
        event_time,
        usage_known,
        watermark,
    } = charge;
    // Every caller has already validated the identity (a client id or a
    // derived lane key); this is only the empty-key backstop.
    if let Err(reason) = validate_lane_key(session_id).and_then(|()| validate_agent(agent_id)) {
        return Ok(refused(reason));
    }
    if amount_usd_cents == 0 || i64::try_from(amount_usd_cents).is_err() {
        return Ok(refused(SharedBudgetRefusal::InvalidAmount));
    }
    let event = match event_time {
        None => None,
        Some(raw) => match OffsetDateTime::parse(raw, &Rfc3339) {
            Ok(t) if EVENT_YEARS.contains(&t.year()) => Some(t),
            _ => return Ok(refused(SharedBudgetRefusal::InvalidEventTime)),
        },
    };
    let cfg = match configured(state) {
        Ok(cfg) => cfg,
        Err(outcome) => return Ok(outcome),
    };
    let cfg = &cfg;
    // One charge can never exceed ten months of budget.
    if amount_usd_cents > cfg.monthly_cap_usd_cents.saturating_mul(10) {
        return Ok(refused(SharedBudgetRefusal::AmountTooLarge));
    }
    let now = rt.now();
    let current = period_at(cfg, now)?;

    // A retry resolves to the pool the first attempt landed in, wherever
    // the fallback would point today: the ledger's replay lookup is
    // scoped to one pool, so without this a retry after a month change
    // would book the same spend twice.
    let existing = ledger.find_shared_reservation_by_key(&principal(), key, OWNER_POOL_PREFIX)?;
    let mut clamped = false;
    let pool_id = match (&existing, event) {
        (Some(found), _) => found.pool_id.clone(),
        (None, Some(t)) => {
            let target = period_at(cfg, t)?;
            if target.pool_id.0 > current.pool_id.0 {
                // Spend that already happened is never refused for a
                // plausible timestamp: book it now and say so.
                clamped = true;
                current.pool_id.clone()
            } else {
                // `prune` deletes whole ended pools and with them the
                // idempotency memory of the charges booked there, so a
                // charge for an event older than every retained pool cannot
                // be told from a replay of one already booked (HORO-2250):
                // a re-swept subagent file after a restart, say. Refuse it
                // rather than recreate the period and book it a second time.
                // A prune records the newest pool it removed (even when no
                // pool remains). Only a period at or before that is refused;
                // a period the budget simply never booked into is not.
                let pruned_through = ledger.shared_retention_horizon(OWNER_POOL_PREFIX)?;
                if pruned_through.is_some_and(|h| target.pool_id.0 <= h.0) {
                    return Ok(refused(SharedBudgetRefusal::EventBeforeRetention));
                }
                target.pool_id
            }
        }
        (None, None) => ledger
            .latest_shared_hold_pool_for_session(&principal(), session_id, OWNER_POOL_PREFIX)?
            .unwrap_or_else(|| current.pool_id.clone()),
    };
    ensure_period_pool(ledger, &pool_id, cfg, now)?;
    if existing.is_none() {
        // Keep every pool total far inside i64 so no later sum can overflow.
        let committed = ledger
            .pool_admission_for(&pool_id, now, source(cfg))?
            .map_or(0, |a| a.settled.saturating_add(a.active));
        if committed.saturating_add(amount_usd_cents) > (i64::MAX / 2) as u64 {
            return Ok(refused(SharedBudgetRefusal::AmountTooLarge));
        }
    }

    // An unknown agent on a subagent charge is explicitly UNKNOWN, not the
    // main executor; any other source without an agent is the main one.
    let attribution = match (agent_id, charge_source) {
        (None, ChargeSource::SubagentTranscript) => {
            ExecutorAttribution::unattributed(Some(charge_source))
        }
        _ => attribution_for(agent_id, charge_source),
    };
    let outcome = ledger.charge_shared_with_watermark(
        SharedPoolChargeRequest {
            pool_id: &pool_id,
            principal_id: &principal(),
            session_id,
            amount: amount_usd_cents,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: key,
            now,
            attribution,
            capacity_source: source(cfg),
            usage_known,
        },
        watermark,
    );
    let outcome = match outcome {
        Ok(o) => o,
        Err(LedgerError::QuotaUnitMismatch { .. }) => {
            return Ok(refused(SharedBudgetRefusal::PoolUnitMismatch))
        }
        Err(e) => return Err(e.into()),
    };
    let executor_kind_of = |r: &SharedPoolReservation| {
        r.executor_kind.ok_or(SharedBudgetError::Internal(
            "a charge row has no executor kind",
        ))
    };
    Ok(match outcome {
        SharedPoolChargeOutcome::Charged {
            reservation,
            admission,
            overrun,
            capacity_known,
        } => SharedBudgetOutcome::Charged {
            reservation_id: reservation.id,
            pool_id: pool_id.0,
            amount_usd_cents,
            already_charged: false,
            executor_kind: executor_kind_of(&reservation)?,
            remaining_usd_cents: admission.remaining(),
            overrun_usd_cents: overrun,
            capacity_known,
            event_time_clamped: clamped,
        },
        SharedPoolChargeOutcome::AlreadyCharged(reservation) => {
            let admission = ledger.pool_admission_for(&pool_id, now, source(cfg))?;
            SharedBudgetOutcome::Charged {
                reservation_id: reservation.id,
                pool_id: pool_id.0,
                amount_usd_cents,
                already_charged: true,
                executor_kind: executor_kind_of(&reservation)?,
                remaining_usd_cents: admission.map_or(0, |a| a.remaining()),
                overrun_usd_cents: admission.map_or(0, |a| a.overrun()),
                capacity_known: admission.is_some_and(|a| a.capacity_known),
                event_time_clamped: false,
            }
        }
        SharedPoolChargeOutcome::KeyConflict(_) => refused(SharedBudgetRefusal::KeyConflict),
        SharedPoolChargeOutcome::NoPool => {
            return Err(SharedBudgetError::Internal(
                "pool missing right after creation",
            ))
        }
    })
}

/// An opaque, stable display id for a session in log lines: the first eight
/// hex digits of its SHA-256. Log lines never carry the session or agent id
/// themselves, a path or a transcript excerpt.
pub fn opaque_id(session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(session_id.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A structured log line for a flagged subagent transcript charge
/// (mismatch, unverified, unpriced or unmeasured), or `None` when the
/// charge was clean. Status counters are volatile; this line and the
/// ledger's `usage_known` flag are the durable record.
pub fn transcript_charge_log(session_id: &str, outcome: &SharedBudgetOutcome) -> Option<String> {
    let SharedBudgetOutcome::TranscriptCharged {
        amount_charged_usd_cents,
        cumulative_usd_cents,
        unmeasured,
        unpriced,
        transcript_unverified,
        binding_mismatch,
        ..
    } = outcome
    else {
        return None;
    };
    if !(*unmeasured || *unpriced || *transcript_unverified || *binding_mismatch) {
        return None;
    }
    Some(format!(
        "shared budget event=subagent_charge lane={} unmeasured={unmeasured} unpriced={unpriced} \
         unverified={transcript_unverified} binding_mismatch={binding_mismatch} \
         charged={amount_charged_usd_cents}c cumulative={cumulative_usd_cents}c",
        opaque_id(session_id)
    ))
}

/// The structured log line for a `SettleTail` outcome.
pub fn tail_log(session_id: &str, outcome: &SharedBudgetOutcome) -> String {
    match outcome {
        SharedBudgetOutcome::TailSettled {
            amount_charged_usd_cents,
            already_charged,
            unmeasured,
            unpriced,
            transcript_unverified,
            binding_mismatch,
            ..
        } => format!(
            "shared budget event=settle_tail lane={} charged={amount_charged_usd_cents}c \
             already={already_charged} unmeasured={unmeasured} unpriced={unpriced} \
             unverified={transcript_unverified} binding_mismatch={binding_mismatch}",
            opaque_id(session_id)
        ),
        _ => format!(
            "shared budget event=settle_tail lane={} not_applied",
            opaque_id(session_id)
        ),
    }
}

/// What settling a `Stop` did (HORO-2196). Content-free: it is logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnSettlement {
    /// No shared-budget file: nothing was consulted or written.
    NotConfigured,
    /// The session id is empty or reserved; there is no lane to settle.
    NotApplicable,
    /// The lane has no unsettled hold (the turn was never admitted, or it
    /// was already settled -- a retried `Stop` lands here).
    NoHold,
    Settled {
        reservation_id: libra_governor_domain::SharedPoolReservationId,
        pool_id: String,
        hold_usd_cents: u64,
        settled_usd_cents: u64,
        /// False when the hold amount was settled because the window could
        /// not be measured.
        usage_known: bool,
        /// How far the settled amount exceeds the hold (never clamped).
        overrun_usd_cents: u64,
        /// Why the window was not measured; `None` when it was.
        unmeasured_reason: Option<&'static str>,
    },
    /// The hold was already settled by another call (lost a race).
    AlreadySettled,
}

impl TurnSettlement {
    /// A short, content-free label for the daemon log.
    pub fn label(&self) -> String {
        match self {
            Self::NotConfigured => "shared budget not configured".to_string(),
            Self::NotApplicable => "shared budget: session not applicable".to_string(),
            Self::NoHold => "shared budget: no unsettled hold".to_string(),
            Self::AlreadySettled => "shared budget: hold already settled".to_string(),
            Self::Settled {
                hold_usd_cents,
                settled_usd_cents,
                usage_known,
                overrun_usd_cents,
                unmeasured_reason,
                ..
            } => format!(
                "shared budget: settled {settled_usd_cents}c of {hold_usd_cents}c hold \
                 (usage_known={usage_known}, overrun={overrun_usd_cents}c, reason={})",
                unmeasured_reason.unwrap_or("measured")
            ),
        }
    }
}

/// Most `message.id`s a watermark remembers. A turn is a few dozen
/// messages; this keeps tail-block protection across several windows while
/// bounding the row.
const MAX_WATERMARK_IDS: usize = libra_governor_ledger::WATERMARK_ID_CAP;

/// Where the next window of a main-executor lane starts: the persisted
/// transcript high-water mark (newest record timestamp counted, plus the
/// message ids counted up to it), else -- legacy rows and lanes whose
/// windows never counted a record -- the settle time of the latest settled
/// hold, else the oldest hold's creation.
fn lane_window(
    ledger: &LedgerStore,
    session_id: &str,
    holds: &[SharedPoolReservation],
) -> Result<Option<(OffsetDateTime, Vec<String>)>, SharedBudgetError> {
    let mark = ledger.shared_lane_watermark(
        &principal(),
        session_id,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    // Ids are remembered even when no timestamp mark exists.
    let ids = mark
        .as_ref()
        .map(|m| m.message_ids.clone())
        .unwrap_or_default();
    if let Some(at) = mark.as_ref().and_then(|m| m.at) {
        return Ok(Some((at, ids)));
    }
    Ok(holds
        .iter()
        .filter(|h| h.state == ReservationState::Settled)
        .filter_map(|h| h.settled_at)
        .max()
        .or_else(|| holds.iter().map(|h| h.created_at).min())
        .map(|t| (t, ids)))
}

fn merged_ids(previous: &[String], counted: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(previous.len() + counted.len());
    let mut seen = HashSet::new();
    for id in previous.iter().chain(counted) {
        if seen.insert(id.as_str()) {
            out.push(id.clone());
        }
    }
    if out.len() > MAX_WATERMARK_IDS {
        out.drain(..out.len() - MAX_WATERMARK_IDS);
    }
    out
}

/// The hold a `Stop`, a `SessionEnd` or the flush probe acts on: the lane's
/// newest non-charge hold by creation time, in ANY state, and only when it is
/// still unsettled (`active`, expired-but-unswept included, or `expired` and
/// unspent). Gateway and subagent-charge rows are not turn holds and never
/// qualify.
///
/// Taking the newest hold of any state, rather than the newest
/// `active`/`expired` one, keeps an older expired hold whose records a later
/// hold's settlement already counted (a crash, then a resume in the same
/// session) from being booked again, flat, by a late or duplicate `Stop`
/// (HORO-2440). A late settle after expiry is recorded in the hold's own row,
/// in the hold's own period.
fn pending_hold(holds: &[SharedPoolReservation]) -> Option<&SharedPoolReservation> {
    holds
        .iter()
        .filter(|h| {
            !matches!(
                h.charge_source,
                Some(ChargeSource::Gateway | ChargeSource::SubagentTranscript)
            )
        })
        .max_by_key(|h| h.created_at)
        .filter(|h| match h.state {
            ReservationState::Active => true,
            ReservationState::Expired => h.settled_amount.is_none(),
            _ => false,
        })
}

/// Settles the session's main-executor turn hold at `Stop` (HORO-2196).
///
/// Called once per `Finalize`, before and independently of the legacy task
/// finalization: the shared budget needs no preflight task. With no file in
/// force it does nothing at all.
///
/// # Which hold, which window
///
/// The target is the lane's most recently created hold still `active`
/// (expired-but-unswept included) or `expired`; a late settle after expiry
/// is recorded in the hold's own row, in the hold's own period.
///
/// The window is every transcript record **strictly after** the lane's
/// watermark: the latest `settled_at` of the lane's settled holds, or, when
/// none has settled yet, the creation time of the lane's oldest hold. The
/// watermark is derived from existing ledger rows (no migration), and it
/// advances only when a hold actually settles, so:
///
/// - two consecutive Stops never count a record twice;
/// - a crashed turn (no Stop) is measured by the *next* Stop: its hold
///   expired unsettled, so the watermark did not move past its records.
///   The abandoned hold itself is reclaimed by TTL (`Admit`'s sweep).
///
/// A record the host flushes to the file *after* the Stop that should have
/// covered it, but stamped before that Stop, falls behind the watermark and
/// is not counted (Claude Code writes its transcript asynchronously). The
/// window it was missing from settled either measured-short or at the hold
/// amount; this is the known limit of a timestamp watermark.
///
/// # Outcomes
///
/// - measured and bound to the session: settle at the priced USD cents,
///   `usage_known=true`. The amount may exceed the hold; the overrun is
///   recorded and later `Admit`s are refused while `remaining < hold`.
/// - the transcript names another session: charge nothing, leave the hold
///   (it expires by TTL), count the mismatch.
/// - anything unmeasurable (no path, missing/rotated/truncated file, over
///   the cap, no usage in the window, session field absent, unpriced
///   model): settle at the **hold amount** with `usage_known=false`.
/// - the file is present but invalid: settle at the hold amount (overrides
///   from an untrusted file are not used).
/// - no hold: nothing.
/// - `prompt_id` names a prompt whose hold already settled (a replayed
///   `Stop`): nothing, even when a newer hold is pending. Without a
///   `prompt_id` a duplicate cannot be told from a real `Stop` whose
///   transcript has not flushed, and settles the pending hold.
///
/// `session_id` is the lane key, already derived by [`client_lane`]; it is
/// not re-validated as a client identity (HORO-2282).
pub fn settle_turn(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: Option<&str>,
    prompt_id: Option<&str>,
) -> Result<TurnSettlement, SharedBudgetError> {
    let prompt_id = usable_prompt(prompt_id);
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(TurnSettlement::NotConfigured);
    }
    if validate_lane_key(session_id).is_err() {
        return Ok(TurnSettlement::NotApplicable);
    }
    let holds = ledger.shared_lane_holds(
        &principal(),
        session_id,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    // A `Stop` for a prompt whose own hold already settled is a replay (a
    // duplicate or late delivery). The lane's pending hold now belongs to a
    // LATER turn; settling it from this stale window would book a turn that
    // has not happened (HORO-2250).
    if let Some(p) = prompt_id.filter(|p| !p.trim().is_empty()) {
        // Any prompt a hold accepted (first or renewed, kept after a prune)
        // names its hold; a Stop for a hold that is not the pending one is a
        // replay. A prompt with no mapping falls back to the first-prompt
        // key (holds admitted before the mapping existed).
        let key = hold_key(session_id, None, "p", p);
        let replay = match ledger.hold_for_prompt(&principal(), session_id, p)? {
            Some(accepted) => pending_hold(&holds).is_none_or(|t| t.id != accepted),
            // No mapping (a hold admitted before migration 0024): the first
            // prompt's key is all there is.
            None => holds
                .iter()
                .any(|h| h.state == ReservationState::Settled && h.idempotency_key == key),
        };
        if replay {
            return Ok(TurnSettlement::AlreadySettled);
        }
    }
    // `enforcement = gateway` (S11f): nothing here books spend unless a hold
    // from before the flip is still pending, which settles by transcript below.
    // Afterwards the lane's watermark moves past the gateway-metered turns
    // (see `advance_gateway_mark`), without booking anything.
    let settlement = match pending_hold(&holds) {
        None => TurnSettlement::NoHold,
        Some(target) => match settle_hold_from_window(
            ledger,
            rt,
            &state,
            session_id,
            &holds,
            target,
            transcript_path,
            true,
        )? {
            WindowOutcome::Settled(settlement) => settlement,
            // Unreachable with `book_flat`: an unmeasured window books the hold.
            WindowOutcome::NotBooked { .. } => TurnSettlement::NoHold,
        },
    };
    if let SharedBudgetFileState::Valid(cfg) = &state {
        if cfg.enforcement == Enforcement::Gateway {
            advance_gateway_mark(ledger, rt, cfg, session_id)?;
        }
    }
    Ok(settlement)
}

/// Whether the current period's pool holds a gateway row for `session_id`.
fn session_is_routed(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    cfg: &SharedBudgetConfig,
    session_id: &str,
) -> Result<bool, SharedBudgetError> {
    let period = period_at(cfg, rt.now())?;
    Ok(ledger.has_gateway_row_for_session(&period.pool_id, &principal(), session_id)?)
}

/// Gateway-mode bookkeeping for a hook that books nothing (S11f).
///
/// A session with no gateway row in the current pool bypassed the gateway:
/// it is counted as unrouted (detection only; Codex lanes are not Claude
/// traffic and are skipped) and nothing is written. A routed session's
/// spend is the gateway's, so the lane's persisted watermark is moved to
/// now by a zero-amount settled row. Without it, a later flip back to hooks
/// would measure a window that starts before the gateway turns and book
/// their spend a second time (an over-count the hooks window logic cannot
/// otherwise see).
fn advance_gateway_mark(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    cfg: &SharedBudgetConfig,
    session_id: &str,
) -> Result<(), SharedBudgetError> {
    if session_id.starts_with(PROVIDER_LANE_PREFIX) {
        return Ok(());
    }
    if !session_is_routed(ledger, rt, cfg, session_id)? {
        rt.note(|t| {
            if t.unrouted_sessions.len() < MAX_UNROUTED_SESSIONS {
                t.unrouted_sessions.insert(opaque_id(session_id));
            }
        });
        return Ok(());
    }
    let now = rt.now();
    let period = period_at(cfg, now)?;
    let key = format!(
        "gateway-mark:{}|{}",
        lp(session_id),
        now.unix_timestamp_nanos()
    );
    let mark = SettleWatermark {
        at: Some(now),
        message_ids: Vec::new(),
    };
    match ledger.charge_shared_with_watermark(
        SharedPoolChargeRequest {
            pool_id: &period.pool_id,
            principal_id: &principal(),
            session_id,
            amount: 0,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: &key,
            now,
            attribution: attribution_for(None, ChargeSource::TurnHold),
            capacity_source: source(cfg),
            usage_known: true,
        },
        Some(&mark),
    ) {
        Ok(_) => Ok(()),
        Err(LedgerError::QuotaUnitMismatch { .. }) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The part of a subagent's file cost that the gateway metered and no hook
/// booked, recorded as the largest `g<N>` key under its family prefix.
fn gateway_metered_offset(ledger: &LedgerStore, prefix: &str) -> Result<u64, SharedBudgetError> {
    let tag = format!("{prefix}g");
    Ok(ledger
        .shared_charge_keys_by_prefix(&principal(), &tag, OWNER_POOL_PREFIX)?
        .iter()
        .filter_map(|k| k.strip_prefix(&tag)?.parse::<u64>().ok())
        .max()
        .unwrap_or(0))
}

/// What [`settle_hold_from_window`] did.
enum WindowOutcome {
    Settled(TurnSettlement),
    /// The window could not be measured and the caller does not book the flat
    /// hold: nothing was written. `reason` is why it was not measured.
    NotBooked {
        reason: Option<&'static str>,
    },
}

/// Settles `target` from the transcript records after the lane's watermark:
/// the measuring half of [`settle_turn`], shared with `SessionEnd`
/// (HORO-2440). See [`settle_turn`] for the outcome table.
///
/// `book_flat` says what an unmeasurable window does. `true` (a `Stop`, or a
/// `SessionEnd` of a live hold) settles the hold amount with
/// `usage_known=false`. `false` (a `SessionEnd` of an expired hold, whose
/// capacity was already released) books measured spend only and otherwise
/// writes nothing.
#[allow(clippy::too_many_arguments)] // one settlement's inputs; a struct would only rename them
fn settle_hold_from_window(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    holds: &[SharedPoolReservation],
    target: &SharedPoolReservation,
    transcript_path: Option<&str>,
    book_flat: bool,
) -> Result<WindowOutcome, SharedBudgetError> {
    let (after, previous_ids) =
        lane_window(ledger, session_id, holds)?.unwrap_or((target.created_at, Vec::new()));
    let counted_ids: HashSet<String> = previous_ids.iter().cloned().collect();

    let now = rt.now();
    let (actual, reason, watermark): (Option<u64>, Option<&'static str>, Option<SettleWatermark>) =
        match state {
            SharedBudgetFileState::Valid(cfg) => {
                let observation = match transcript_path {
                    None => PricedObservation::Unavailable(UsageUnavailable::NoTranscriptPath),
                    Some(path) => observe_priced(
                        std::path::Path::new(path),
                        ReadMode::ParentWindow {
                            after,
                            counted_ids: &counted_ids,
                            horizon: now + FUTURE_SKEW,
                        },
                        session_id,
                        &cfg.pricing_overrides.table(),
                        BUDGET_SCAN_CAP_BYTES,
                    ),
                };
                match observation {
                    PricedObservation::Priced(window) => {
                        rt.note(|t| {
                            t.id_less_records += window.id_less_records;
                            t.foreign_lines += window.foreign_lines;
                        });
                        (
                            Some(window.cents),
                            None,
                            Some(SettleWatermark {
                                // In bound by construction; the year check
                                // keeps a pathological stamp out of storage.
                                at: window
                                    .last_event_time
                                    .filter(|t| EVENT_YEARS.contains(&t.year())),
                                message_ids: merged_ids(&previous_ids, &window.message_ids),
                            }),
                        )
                    }
                    // Every usage line named another session: nothing here is
                    // this lane's spend, and none of it is imported. The turn
                    // is not free either, so the hold amount is booked,
                    // flagged. The watermark does not move: it only ever
                    // advances to the lane's OWN counted records.
                    PricedObservation::SessionMismatch => {
                        rt.note(|t| t.binding_mismatches += 1);
                        (None, Some("binding_mismatch"), None)
                    }
                    // A record stamped beyond now + skew cannot be trusted
                    // and must never become the watermark.
                    // The in-bound own records are still measured spend:
                    // the window books max(priced, hold). Above the hold the
                    // priced amount is recorded as measured; at or below it
                    // the hold stands, unmeasured.
                    PricedObservation::FutureTimestamp {
                        priced_cents,
                        newest_in_bound,
                        message_ids,
                    } => {
                        rt.note(|t| t.future_timestamps += 1);
                        (
                            priced_cents.filter(|c| !book_flat || *c > target.amount),
                            Some("future_timestamp"),
                            // The mark advances only when the in-bound records
                            // were priced, and only to the newest of them. The
                            // future-stamped lines stay after the mark and are
                            // re-evaluated every window: each is counted exactly
                            // once, when its stamp comes within the horizon.
                            priced_cents.map(|_| SettleWatermark {
                                at: newest_in_bound.filter(|t| EVENT_YEARS.contains(&t.year())),
                                message_ids: merged_ids(&previous_ids, &message_ids),
                            }),
                        )
                    }
                    PricedObservation::SessionUnverified => {
                        rt.note(|t| t.unverified += 1);
                        (None, Some("transcript_unverified"), None)
                    }
                    PricedObservation::MalformedUsage => (None, Some("usage_malformed"), None),
                    PricedObservation::UnpricedModels(models) => {
                        rt.note_unpriced(&models);
                        (None, Some("unpriced_model"), None)
                    }
                    PricedObservation::Unavailable(why) => (
                        None,
                        Some(match why {
                            UsageUnavailable::NoTranscriptPath => "no_transcript_path",
                            UsageUnavailable::Unreadable => "transcript_unreadable",
                            UsageUnavailable::ScanCapReached => "scan_cap_reached",
                            UsageUnavailable::NoUsageInWindow => "no_usage_in_window",
                            UsageUnavailable::TurnIncomplete | UsageUnavailable::Inconsistent => {
                                "transcript_inconsistent"
                            }
                        }),
                        None,
                    ),
                }
            }
            // An invalid file: the pricing it would supply is not trusted.
            SharedBudgetFileState::Invalid(_) => (None, Some("config_invalid"), None),
            SharedBudgetFileState::Absent => {
                return Ok(WindowOutcome::Settled(TurnSettlement::NotConfigured))
            }
        };
    // The watermark still advances past the skipped window: leaving it would
    // re-read the same implausible lines in every later Stop of the session
    // and settle each of those turns at its hold too, hiding real spend.
    let (actual, reason, watermark) = if implausible_measurement(rt, state, actual) {
        (None, Some(IMPLAUSIBLE_USAGE_REASON), watermark)
    } else {
        (actual, reason, watermark)
    };
    if actual.is_none() && !book_flat {
        return Ok(WindowOutcome::NotBooked { reason });
    }
    if reason.is_some() {
        rt.note(|t| t.unmeasured_settlements += 1);
    }

    let outcome = ledger.settle_shared_with_watermark(
        target.id,
        actual,
        now,
        ExecutorAttribution::main_executor(Some(ChargeSource::TurnHold)),
        watermark.as_ref(),
    )?;
    Ok(WindowOutcome::Settled(match outcome {
        SharedPoolSettleOutcome::Settled {
            reservation,
            overrun,
            ..
        } => TurnSettlement::Settled {
            reservation_id: reservation.id,
            pool_id: reservation.pool_id.0.clone(),
            hold_usd_cents: reservation.amount,
            settled_usd_cents: reservation.settled_amount.unwrap_or(reservation.amount),
            usage_known: reservation.usage_known.unwrap_or(false),
            overrun_usd_cents: overrun.unwrap_or(0),
            unmeasured_reason: reason,
        },
        SharedPoolSettleOutcome::AlreadyFinal(_) | SharedPoolSettleOutcome::NotFound => {
            TurnSettlement::AlreadySettled
        }
    }))
}

/// What settling a Codex `Stop` did (HORO-2282). Content-free: it is logged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexSettlement {
    /// No budget file, or Codex is not enrolled (no marker): nothing was read
    /// or written.
    NotConfigured,
    /// The session id is empty or reserved, or the turn id is empty or too
    /// long to have been recorded: there is nothing to settle or key a
    /// charge on.
    NotApplicable,
    /// The turn's mapped hold settled.
    Settled {
        reservation_id: libra_governor_domain::SharedPoolReservationId,
        pool_id: String,
        hold_usd_cents: u64,
        settled_usd_cents: u64,
        /// False when the hold amount was settled because the turns could
        /// not be measured and priced.
        usage_known: bool,
        /// How far the settled amount exceeds the hold (never clamped).
        overrun_usd_cents: u64,
        /// How many turns of the hold were measured.
        turns: usize,
        /// Why the hold was not (fully) measured; `None` when it was.
        unmeasured_reason: Option<&'static str>,
    },
    /// The turn's hold is already final (a replayed `Stop`), or its row has
    /// been pruned: nothing was written.
    AlreadySettled,
    /// No hold was mapped to the turn, so it was charged after the fact under
    /// `codex-turn:<lane>|<turn>`. A pending hold of another turn is never
    /// touched.
    Unadmitted {
        reservation_id: libra_governor_domain::SharedPoolReservationId,
        charged_usd_cents: u64,
        usage_known: bool,
        /// True when this turn was already charged (a retry): no new row.
        already_charged: bool,
        unmeasured_reason: Option<&'static str>,
    },
    /// An unadmitted turn that was not charged, and why.
    Unbooked(&'static str),
}

impl CodexSettlement {
    /// A short, content-free label for the daemon log.
    pub fn label(&self) -> String {
        match self {
            Self::NotConfigured => "shared budget: codex not enrolled".to_string(),
            Self::NotApplicable => "shared budget: codex turn not applicable".to_string(),
            Self::AlreadySettled => "shared budget: codex hold already settled".to_string(),
            Self::Unbooked(why) => {
                format!("shared budget: codex unadmitted turn not charged ({why})")
            }
            Self::Settled {
                hold_usd_cents,
                settled_usd_cents,
                usage_known,
                overrun_usd_cents,
                turns,
                unmeasured_reason,
                ..
            } => format!(
                "shared budget: codex settled {settled_usd_cents}c of {hold_usd_cents}c hold \
                 over {turns} turn(s) (usage_known={usage_known}, overrun={overrun_usd_cents}c, \
                 reason={})",
                unmeasured_reason.unwrap_or("measured")
            ),
            Self::Unadmitted {
                charged_usd_cents,
                usage_known,
                already_charged,
                unmeasured_reason,
                ..
            } => format!(
                "shared budget: codex unadmitted turn charged {charged_usd_cents}c \
                 (usage_known={usage_known}, already={already_charged}, reason={})",
                unmeasured_reason.unwrap_or("measured")
            ),
        }
    }
}

/// The label an unmeasurable Codex turn is flagged with. The same spellings
/// the Claude settlement uses.
fn codex_unavailable_reason(why: UsageUnavailable) -> &'static str {
    match why {
        UsageUnavailable::NoTranscriptPath => "no_transcript_path",
        UsageUnavailable::Unreadable => "transcript_unreadable",
        UsageUnavailable::ScanCapReached => "scan_cap_reached",
        UsageUnavailable::NoUsageInWindow => "no_usage_in_window",
        UsageUnavailable::TurnIncomplete | UsageUnavailable::Inconsistent => {
            "transcript_inconsistent"
        }
    }
}

/// Measures and prices every turn in `turn_ids` from one Codex rollout.
///
/// Returns the cents to book as a measurement (`None` = book the hold amount,
/// unmeasured) and the reason the turns were not all measured. Each turn is
/// read by its own `turn_id`, never by `root_turn_id` and never as a session
/// window, and priced on its own (rounded up once per turn).
///
/// If any turn is unmeasurable the result is `max(priced_sum, hold)`: the
/// priced part counts as a measurement only when it exceeds the hold, so an
/// interrupted turn's spend cannot be lost by measuring only the turn the
/// `Stop` names (the same rule as the Claude `future_timestamp` window).
fn measure_codex_turns(
    rt: &SharedBudgetRuntime,
    cfg: &SharedBudgetConfig,
    session_id: &str,
    turn_ids: &[String],
    model: Option<&str>,
    transcript_path: Option<&str>,
    hold: u64,
) -> (Option<u64>, Option<&'static str>) {
    let table = cfg.pricing_overrides.table();
    // The rollout carries no model: it is the host's claim in the `Stop`
    // payload. Without a price the turns cannot be measured in cents.
    let Some(model) = model.filter(|m| table.lookup(m).is_some()) else {
        if let Some(m) = model {
            rt.note_unpriced(&[m.to_string()]);
        }
        return (None, Some("unpriced_model"));
    };
    let Some(path) = transcript_path else {
        return (None, Some("no_transcript_path"));
    };
    let capped = turn_ids.len() > MAX_CODEX_HOLD_TURNS;
    let turn_ids = &turn_ids[..turn_ids.len().min(MAX_CODEX_HOLD_TURNS)];
    let mut priced_sum: u64 = 0;
    let mut reason: Option<&'static str> = None;
    for turn in turn_ids {
        match observe_codex_turn(
            std::path::Path::new(path),
            session_id,
            turn,
            BUDGET_SCAN_CAP_BYTES,
        ) {
            UsageObservation::Measured(usage) => match price_codex_turn(&usage, model, &table) {
                Some(cents) => priced_sum = priced_sum.saturating_add(cents),
                None => {
                    reason.get_or_insert("unpriced_model");
                }
            },
            UsageObservation::Unavailable(why) => {
                reason.get_or_insert(codex_unavailable_reason(why));
            }
        }
    }
    if capped {
        reason = Some("scan_cap_reached");
    }
    match reason {
        None => (Some(priced_sum), None),
        Some(r) => (Some(priced_sum).filter(|sum| *sum > hold), Some(r)),
    }
}

/// Settles a Codex turn at `Stop`, turn-scoped from the rollout (HORO-2282).
///
/// Dark: with no budget file or no `shared-budget.codex` marker it returns
/// [`CodexSettlement::NotConfigured`] before touching the ledger. `session_id`
/// is the host's raw session id; the lane is derived here.
///
/// # Which hold
///
/// Only the hold `turn_id` itself was admitted into (the ledger's prompt
/// mapping). There is deliberately **no** first-prompt-key fallback and **no**
/// "newest pending hold" fallback, unlike [`settle_turn`]: a `Stop` for a turn
/// that was never admitted (a subagent turn firing `Stop` with the parent's
/// session id, say) would otherwise settle the parent's pending hold and make
/// the parent's real `Stop` a replay.
///
/// - the mapped hold is already final, or its row was pruned: nothing is
///   written ([`CodexSettlement::AlreadySettled`]);
/// - no mapping: the turn is charged after the fact, keyed by turn id, at its
///   measured cents or else the hold amount
///   ([`CodexSettlement::Unadmitted`]); a pending hold is untouched.
///
/// # Which turns, which cents
///
/// A re-prompt renews the live hold and maps its turn id to the same hold, so
/// the hold covers every turn mapped to it; the settlement is the sum over all
/// of them, not just the turn the `Stop` names. See [`measure_codex_turns`] for
/// the unmeasurable cases, which always settle at the hold amount or more and
/// never at 0. An invalid budget file settles the hold amount without its
/// overrides. A late settle of an expired hold lands in the hold's own row and
/// period.
///
/// # Cost and locking
///
/// Reading the rollout is blocking file I/O: up to 16 backward scans of at
/// most `BUDGET_SCAN_CAP_BYTES` each, performed while the caller holds the
/// `&mut LedgerStore`. C3 must not call this while holding the ledger/server
/// lock any longer than the request needs, and should do the cheap checks
/// (marker, ids) before taking it.
///
/// The post-hoc charge is booked to the period of the settle time: the reader
/// returns no record timestamps, so the record's own event time is not used.
///
/// # Recovery (HORO-2284)
///
/// After the `Stop`'s own outcome, and only past the same marker gate, the
/// lane is recovered: every `expired`, unsettled hold with a turn mapping is
/// settled late by its own turn ids in its own row and period (measured, else
/// the hold amount, never zero), and the lane's newest measured settled hold
/// is trued up by [`trueup_codex_hold`]. Neither changes this call's result.
pub fn settle_codex_turn(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    turn_id: &str,
    model: Option<&str>,
    transcript_path: Option<&str>,
) -> Result<CodexSettlement, SharedBudgetError> {
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) || !rt.codex_enrolled() {
        return Ok(CodexSettlement::NotConfigured);
    }
    let Some(turn_id) = usable_prompt(Some(turn_id)) else {
        return Ok(CodexSettlement::NotApplicable);
    };
    let Ok(lane) = client_lane(session_id, Some(CODEX_PROVIDER)) else {
        return Ok(CodexSettlement::NotApplicable);
    };
    // The hold to true up is the lane's newest settled one as of *before*
    // this call, so a hold settled by this very call is not re-read at once.
    let trueup_target = trueup_candidate(ledger, &lane).ok().flatten();
    let primary = match ledger.hold_for_prompt(&principal(), &lane, turn_id)? {
        Some(hold_id) => settle_codex_hold(
            ledger,
            rt,
            &state,
            session_id,
            &lane,
            turn_id,
            hold_id,
            model,
            transcript_path,
        ),
        None => charge_unadmitted_codex_turn(
            ledger,
            rt,
            &state,
            session_id,
            &lane,
            turn_id,
            model,
            transcript_path,
        ),
    };
    // Recovery is best effort and never changes the outcome of this `Stop`:
    // whatever it could not do (a busy ledger, say) is counted in telemetry
    // and retried, idempotently, at the lane's next settle.
    recover_codex_lane(
        ledger,
        rt,
        &state,
        session_id,
        &lane,
        trueup_target,
        model,
        transcript_path,
    );
    primary
}

/// Most expired, unsettled holds one settle recovers; the rest wait for the
/// lane's next settle.
const MAX_CODEX_RECOVERIES_PER_SETTLE: usize = 16;

/// The lane's newest settled hold whose cents were measured. A hold settled
/// at the flat hold amount (`usage_known=false`) is never re-measured: a
/// true-up only ever adds to a measurement.
fn trueup_candidate(
    ledger: &LedgerStore,
    lane: &str,
) -> Result<Option<libra_governor_domain::SharedPoolReservationId>, SharedBudgetError> {
    let holds = ledger.shared_lane_holds(
        &principal(),
        lane,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    Ok(holds
        .iter()
        .filter(|h| {
            h.state == ReservationState::Settled
                && h.usage_known == Some(true)
                && h.settled_amount.is_some()
        })
        .max_by_key(|h| (h.settled_at, h.created_at))
        .map(|h| h.id))
}

/// Recovers a Codex lane at its next settle (HORO-2284): settles every
/// expired, unsettled hold by its own turn ids, then trues up
/// `trueup_target`. See [`settle_codex_turn`].
///
/// Each step is isolated: a hold that fails is counted
/// ([`SharedBudgetRuntime::codex_recovery_errors`]) and skipped, and the
/// remaining holds and the true-up still run.
#[allow(clippy::too_many_arguments)]
fn recover_codex_lane(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    lane: &str,
    trueup_target: Option<libra_governor_domain::SharedPoolReservationId>,
    model: Option<&str>,
    transcript_path: Option<&str>,
) {
    let holds = match ledger.shared_lane_holds(
        &principal(),
        lane,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    ) {
        Ok(holds) => holds,
        Err(e) => {
            rt.note_recovery_error("list", &e.into());
            Vec::new()
        }
    };
    let mut recovered = 0;
    for hold in holds
        .iter()
        .filter(|h| h.state == ReservationState::Expired && h.settled_amount.is_none())
    {
        if recovered >= MAX_CODEX_RECOVERIES_PER_SETTLE {
            break;
        }
        // Only a hold with a recorded turn mapping is a Codex turn of this
        // lane. Unmapped holds are skipped before the cap is applied, so
        // they cannot starve a mapped one.
        let first = match ledger.prompts_for_hold(&principal(), lane, hold.id) {
            Ok(turns) => match turns.into_iter().next() {
                Some(first) => first,
                None => continue,
            },
            Err(e) => {
                rt.note_recovery_error("orphan", &e.into());
                continue;
            }
        };
        recovered += 1;
        if let Err(e) = settle_codex_hold(
            ledger,
            rt,
            state,
            session_id,
            lane,
            &first,
            hold.id,
            model,
            transcript_path,
        ) {
            rt.note_recovery_error("orphan", &e);
        }
    }
    if let Some(id) = trueup_target {
        if let Err(e) = trueup_codex_hold(
            ledger,
            rt,
            state,
            session_id,
            lane,
            id,
            model,
            transcript_path,
        ) {
            rt.note_recovery_error("trueup", &e);
        }
    }
}

/// Whether the rollout's tail holds a `task_complete` line for `turn_id`.
/// The reader that settles a turn does not require one (it is written after
/// the `Stop` hook), so a true-up checks for itself that the turn is over.
fn codex_turn_complete(path: &str, turn_id: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    // `path` is host-claimed: a FIFO with no writer would block `open` and
    // with it the daemon's serial accept loop. The shared opener opens without
    // blocking and refuses anything that is not a regular file on the handle.
    let Ok(mut file) = crate::usage::open_regular_file(std::path::Path::new(path)) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let start = len.saturating_sub(BUDGET_SCAN_CAP_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    if file
        .take(BUDGET_SCAN_CAP_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    let mut lines = buf.split(|b| *b == b'\n');
    if start > 0 {
        // The window opens mid-line.
        lines.next();
    }
    lines.any(|line| {
        std::str::from_utf8(line)
            .ok()
            .filter(|l| l.contains("task_complete"))
            .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .is_some_and(|v| {
                v["type"] == "event_msg"
                    && v["payload"]["type"] == "task_complete"
                    && v["payload"]["turn_id"] == turn_id
            })
    })
}

/// Books what a settled, measured Codex hold under-counted (HORO-2284).
///
/// The final `token_usage_record` can still sit in Codex's writer queue when
/// `Stop` settles, which the reader cannot detect, so the hold settles short.
/// Once every turn of the hold has its `task_complete` line, the hold is
/// measured again and the difference is booked as a charge keyed
/// `codex-trueup:<lane>|<hold id>|c<cumulative cents>`.
///
/// - The baseline is the hold's settled amount plus every true-up already
///   booked for the hold (summed by key prefix across periods, plus what a
///   prune folded into the charge floor). Only `measured - baseline > 0` is
///   booked: a smaller measurement books nothing and nothing is ever
///   refunded.
/// - The prune floor for this family is currently redundant: a hold's row and
///   its true-ups share one pool and are pruned together, after which this
///   function finds no hold row and books nothing. The floor is kept as
///   defence in depth, for a true-up whose row outlives its hold's.
/// - The key names the hold's own row id, which cannot change, not a turn id:
///   a turn that joined the hold later could otherwise change the key and let
///   a replay book twice.
/// - The delta lands in the hold's own period (the pool it was admitted
///   into), even when that month has closed. If that pool or the hold row has
///   been pruned, nothing is booked.
#[allow(clippy::too_many_arguments)]
fn trueup_codex_hold(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    lane: &str,
    hold_id: libra_governor_domain::SharedPoolReservationId,
    model: Option<&str>,
    transcript_path: Option<&str>,
) -> Result<(), SharedBudgetError> {
    let SharedBudgetFileState::Valid(cfg) = state else {
        return Ok(());
    };
    let (Some(model), Some(path)) = (model, transcript_path) else {
        return Ok(());
    };
    let holds = ledger.shared_lane_holds(
        &principal(),
        lane,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    let Some(hold) = holds.iter().find(|h| h.id == hold_id) else {
        return Ok(());
    };
    let (ReservationState::Settled, Some(true), Some(settled)) =
        (hold.state, hold.usage_known, hold.settled_amount)
    else {
        return Ok(());
    };
    let turns = ledger.prompts_for_hold(&principal(), lane, hold.id)?;
    if turns.is_empty() || !turns.iter().all(|t| codex_turn_complete(path, t)) {
        return Ok(());
    }
    let (Some(measured), None) = measure_codex_turns(
        rt,
        cfg,
        session_id,
        &turns,
        Some(model),
        Some(path),
        hold.amount,
    ) else {
        return Ok(());
    };
    let prefix = format!("codex-trueup:{}|{}|", lp(lane), hold.id.0);
    let prior =
        ledger.shared_charges_total_by_key_prefix(&principal(), &prefix, OWNER_POOL_PREFIX)?;
    let delta = measured.saturating_sub(settled.saturating_add(prior));
    if delta == 0 {
        return Ok(());
    }
    // The charge books by event time. The hold's creation time falls in the
    // pool it was admitted into; if the configured zone has changed since,
    // the two disagree and nothing is booked rather than booking elsewhere.
    if period_at(cfg, hold.created_at)?.pool_id != hold.pool_id {
        return Ok(());
    }
    let key = format!("{prefix}c{measured}");
    let event_time = rfc(hold.created_at);
    book_charge(
        ledger,
        rt,
        state,
        BookedCharge {
            session_id: lane,
            agent_id: None,
            amount_usd_cents: delta,
            key: &key,
            charge_source: ChargeSource::TurnHold,
            event_time: Some(&event_time),
            usage_known: true,
            watermark: None,
        },
    )?;
    Ok(())
}

/// Handles `SharedBudgetRequest::SettleTurn` (HORO-2283): [`settle_codex_turn`]
/// and its wire answer. A runtime with no budget file or no Codex marker
/// answers `NotConfigured` and writes nothing; every other settlement is
/// reported by its content-free [`CodexSettlement::label`].
pub fn settle_codex_request(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    turn_id: &str,
    model: Option<&str>,
    transcript_path: Option<&str>,
) -> Result<(SharedBudgetOutcome, Option<String>), SharedBudgetError> {
    let settlement = settle_codex_turn(ledger, rt, session_id, turn_id, model, transcript_path)?;
    Ok(match settlement {
        CodexSettlement::NotConfigured => (SharedBudgetOutcome::NotConfigured, None),
        other => {
            let label = other.label();
            (
                SharedBudgetOutcome::CodexTurnSettled {
                    disposition: label.clone(),
                },
                Some(label),
            )
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn settle_codex_hold(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    lane: &str,
    turn_id: &str,
    hold_id: libra_governor_domain::SharedPoolReservationId,
    model: Option<&str>,
    transcript_path: Option<&str>,
) -> Result<CodexSettlement, SharedBudgetError> {
    let holds = ledger.shared_lane_holds(
        &principal(),
        lane,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    // A pruned hold keeps its prompt mapping but not its row: the turn
    // settled long ago.
    let Some(target) = holds.iter().find(|h| h.id == hold_id) else {
        return Ok(CodexSettlement::AlreadySettled);
    };
    if !matches!(
        target.state,
        ReservationState::Active | ReservationState::Expired
    ) {
        return Ok(CodexSettlement::AlreadySettled);
    }
    let mut turns = ledger.prompts_for_hold(&principal(), lane, target.id)?;
    if !turns.iter().any(|t| t == turn_id) {
        turns.push(turn_id.to_string());
    }
    let (actual, reason) = match state {
        SharedBudgetFileState::Valid(cfg) => measure_codex_turns(
            rt,
            cfg,
            session_id,
            &turns,
            model,
            transcript_path,
            target.amount,
        ),
        // An invalid file: the pricing it would supply is not trusted.
        SharedBudgetFileState::Invalid(_) => (None, Some("config_invalid")),
        SharedBudgetFileState::Absent => return Ok(CodexSettlement::NotConfigured),
    };
    let (actual, reason) = if implausible_measurement(rt, state, actual) {
        (None, Some(IMPLAUSIBLE_USAGE_REASON))
    } else {
        (actual, reason)
    };
    if reason.is_some() {
        rt.note(|t| t.unmeasured_settlements += 1);
    }
    let outcome = ledger.settle_shared_with_watermark(
        target.id,
        actual,
        rt.now(),
        ExecutorAttribution::main_executor(Some(ChargeSource::TurnHold)),
        None,
    )?;
    Ok(match outcome {
        SharedPoolSettleOutcome::Settled {
            reservation,
            overrun,
            ..
        } => CodexSettlement::Settled {
            reservation_id: reservation.id,
            pool_id: reservation.pool_id.0.clone(),
            hold_usd_cents: reservation.amount,
            settled_usd_cents: reservation.settled_amount.unwrap_or(reservation.amount),
            usage_known: reservation.usage_known.unwrap_or(false),
            overrun_usd_cents: overrun.unwrap_or(0),
            turns: turns.len().min(MAX_CODEX_HOLD_TURNS),
            unmeasured_reason: reason,
        },
        SharedPoolSettleOutcome::AlreadyFinal(_) | SharedPoolSettleOutcome::NotFound => {
            CodexSettlement::AlreadySettled
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn charge_unadmitted_codex_turn(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    lane: &str,
    turn_id: &str,
    model: Option<&str>,
    transcript_path: Option<&str>,
) -> Result<CodexSettlement, SharedBudgetError> {
    // The hold amount is the fallback charge and only a valid file has one.
    let SharedBudgetFileState::Valid(cfg) = state else {
        return Ok(CodexSettlement::Unbooked("config_invalid"));
    };
    let hold = cfg.turn_hold_usd_cents;
    let (measured, reason) = measure_codex_turns(
        rt,
        cfg,
        session_id,
        &[turn_id.to_string()],
        model,
        transcript_path,
        hold,
    );
    let amount = measured.unwrap_or(hold);
    if amount == 0 {
        // A measured turn that used no tokens costs nothing; the ledger
        // refuses a zero charge and a zero row would carry no information.
        return Ok(CodexSettlement::Unbooked("measured_zero"));
    }
    let key = format!("codex-turn:{}|{}", lp(lane), lp(turn_id));
    let event_time = rfc(rt.now());
    let outcome = book_charge(
        ledger,
        rt,
        state,
        BookedCharge {
            session_id: lane,
            agent_id: None,
            amount_usd_cents: amount,
            key: &key,
            charge_source: ChargeSource::TurnHold,
            event_time: Some(&event_time),
            usage_known: measured.is_some(),
            watermark: None,
        },
    )?;
    Ok(match outcome {
        SharedBudgetOutcome::Charged {
            reservation_id,
            already_charged,
            ..
        } => {
            if !already_charged {
                rt.note(|t| {
                    t.unadmitted_turns += 1;
                    if reason.is_some() {
                        t.unmeasured_charges += 1;
                    }
                });
            }
            CodexSettlement::Unadmitted {
                reservation_id,
                charged_usd_cents: amount,
                usage_known: measured.is_some(),
                already_charged,
                unmeasured_reason: reason,
            }
        }
        // The same turn was charged before, at another amount: it is booked
        // once and never re-priced.
        SharedBudgetOutcome::Refused {
            reason: SharedBudgetRefusal::KeyConflict,
        } => CodexSettlement::Unbooked("already_charged"),
        SharedBudgetOutcome::Refused { .. } => CodexSettlement::Unbooked("refused"),
        _ => CodexSettlement::Unbooked("not_booked"),
    })
}

/// Handles `SharedBudgetRequest::ChargeAgentTranscript` (HORO-2196).
///
/// Reads the subagent's own transcript (bounded, session-bound), prices it
/// cumulatively and books only what is not yet charged for this
/// `(session, agent)` -- or, for an unattributed subagent, this transcript
/// path. See [`SharedBudgetRequest::ChargeAgentTranscript`].
///
/// # Idempotency
///
/// The ledger key is `subagent-transcript:<session>|<family>|c<cumulative>`
/// (a measured delta) or `...|u` (the unmeasured fallback), where
/// `<family>` is the agent id, or a hash of the path when there is none.
/// "Already charged" is the sum of every row under the
/// `subagent-transcript:<session>|<family>|` prefix, across periods, so:
///
/// - a repeated `SubagentStop` with the same transcript books nothing;
/// - a later, larger transcript books only the difference;
/// - an earlier unmeasured fallback counts as already charged, so a later
///   measurement larger than it books the rest, and a smaller one books
///   nothing. A charge is never refunded.
///
/// # Unmeasured fallback
///
/// A missing, unreadable, over-cap, empty, unpriced or unverifiable
/// transcript is never silently omitted: `subagent_unmeasured_charge_usd_cents`
/// (else `turn_hold_usd_cents`) is charged once for the family with
/// `usage_known=false`. A transcript naming another session is refused and
/// charges nothing at all.
pub fn charge_agent_transcript(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    agent_id: Option<&str>,
    agent_transcript_path: &str,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let state = rt.effective().state;
    Ok(charge_transcript_inner(
        ledger,
        rt,
        &state,
        session_id,
        agent_id,
        agent_transcript_path,
        false,
    )?
    .unwrap_or(SharedBudgetOutcome::NotConfigured))
}

/// The shared body of `ChargeAgentTranscript` and the `Stop` sweep. With
/// `sweep` set, a file with nothing measurable yet (missing, unreadable,
/// no assistant record) returns `None` instead of charging the unmeasured
/// fallback: a sweep runs on every `Stop` and must not bill a subagent that
/// simply has not flushed its first record. Genuine problems (mismatch,
/// unverified, unpriced, malformed) still take the fallback.
fn charge_transcript_inner(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    state: &SharedBudgetFileState,
    session_id: &str,
    agent_id: Option<&str>,
    agent_transcript_path: &str,
    sweep: bool,
) -> Result<Option<SharedBudgetOutcome>, SharedBudgetError> {
    use sha2::{Digest, Sha256};

    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(Some(SharedBudgetOutcome::NotConfigured));
    }
    let executor_kind = match validate_identity(session_id, agent_id) {
        // A subagent without a known id is explicitly UNKNOWN, never the
        // main executor.
        Ok(ExecutorKind::AgentAbsent) => ExecutorKind::Unattributed,
        Ok(kind) => kind,
        Err(reason) => return Ok(Some(refused(reason))),
    };
    let cfg = match configured(state) {
        Ok(cfg) => cfg,
        Err(outcome) => return Ok(Some(outcome)),
    };
    let cfg = &cfg;
    let family = match agent_id {
        Some(agent) => format!("agent:{agent}"),
        None => {
            let digest = Sha256::digest(agent_transcript_path.as_bytes());
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            format!("path-sha256:{hex}")
        }
    };
    let prefix = format!("subagent-transcript:{}|{}|", lp(session_id), lp(&family));

    let path = std::path::Path::new(agent_transcript_path);
    let observation = if agent_transcript_path.trim().is_empty() || !path.is_absolute() {
        PricedObservation::Unavailable(UsageUnavailable::NoTranscriptPath)
    } else {
        observe_priced(
            path,
            ReadMode::WholeFile { agent_id },
            session_id,
            &cfg.pricing_overrides.table(),
            BUDGET_SCAN_CAP_BYTES,
        )
    };

    struct Flags {
        unpriced: bool,
        unverified: bool,
        mismatch: bool,
    }
    let (measured, flags): (Option<(u64, Option<OffsetDateTime>)>, Flags) = match observation {
        PricedObservation::Priced(w) => {
            rt.note(|t| t.foreign_lines += w.foreign_lines);
            (
                Some((w.cents, w.last_event_time)),
                Flags {
                    unpriced: false,
                    unverified: false,
                    mismatch: false,
                },
            )
        }
        // Foreign spend is never imported, but a subagent is not free
        // either: the unmeasured fallback is charged (once per family) and
        // the mismatch counted.
        PricedObservation::SessionMismatch => {
            rt.note(|t| t.binding_mismatches += 1);
            (
                None,
                Flags {
                    unpriced: false,
                    unverified: false,
                    mismatch: true,
                },
            )
        }
        PricedObservation::FutureTimestamp { .. } => {
            rt.note(|t| t.future_timestamps += 1);
            (
                None,
                Flags {
                    unpriced: false,
                    unverified: false,
                    mismatch: false,
                },
            )
        }
        PricedObservation::MalformedUsage => (
            None,
            Flags {
                unpriced: false,
                unverified: false,
                mismatch: false,
            },
        ),
        PricedObservation::SessionUnverified => {
            rt.note(|t| t.unverified += 1);
            (
                None,
                Flags {
                    unpriced: false,
                    unverified: true,
                    mismatch: false,
                },
            )
        }
        PricedObservation::UnpricedModels(models) => {
            rt.note_unpriced(&models);
            (
                None,
                Flags {
                    unpriced: true,
                    unverified: false,
                    mismatch: false,
                },
            )
        }
        // In a sweep, a file with nothing readable yet is skipped; a file the
        // read cap truncates is NOT (it would be skipped on every sweep):
        // it takes the flagged unmeasured fallback once.
        PricedObservation::Unavailable(
            UsageUnavailable::NoUsageInWindow
            | UsageUnavailable::Unreadable
            | UsageUnavailable::NoTranscriptPath,
        ) if sweep => return Ok(None),
        PricedObservation::Unavailable(_) => (
            None,
            Flags {
                unpriced: false,
                unverified: false,
                mismatch: false,
            },
        ),
    };

    let summed =
        ledger.shared_charges_total_by_key_prefix(&principal(), &prefix, OWNER_POOL_PREFIX)?;
    // `enforcement = gateway` (S11f): the gateway already meters these calls,
    // so a subagent's transcript is never charged. For a routed session the
    // part of the file the gateway metered is recorded as a zero-amount
    // offset row, so a later flip back to hooks charges only what follows.
    if cfg.enforcement == Enforcement::Gateway {
        if let Some((cumulative, _)) = measured {
            let offset = cumulative.saturating_sub(summed);
            if offset > gateway_metered_offset(ledger, &prefix)?
                && session_is_routed(ledger, rt, cfg, session_id)?
            {
                let now = rt.now();
                let period = period_at(cfg, now)?;
                let key = format!("{prefix}g{offset}");
                let attribution = match agent_id {
                    None => {
                        ExecutorAttribution::unattributed(Some(ChargeSource::SubagentTranscript))
                    }
                    Some(_) => attribution_for(agent_id, ChargeSource::SubagentTranscript),
                };
                match ledger.charge_shared_with_watermark(
                    SharedPoolChargeRequest {
                        pool_id: &period.pool_id,
                        principal_id: &principal(),
                        session_id,
                        amount: 0,
                        unit: &QuotaUnit::UsdCents,
                        idempotency_key: &key,
                        now,
                        attribution,
                        capacity_source: source(cfg),
                        usage_known: true,
                    },
                    None,
                ) {
                    Ok(_) | Err(LedgerError::QuotaUnitMismatch { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        return Ok(Some(refused(SharedBudgetRefusal::GatewayMetered)));
    }
    let already = summed.saturating_add(gateway_metered_offset(ledger, &prefix)?);
    let (amount, key, event_time, usage_known) = match measured {
        Some((cumulative, last_event)) => {
            let delta = cumulative.saturating_sub(already);
            let event_time = last_event
                .filter(|t| EVENT_YEARS.contains(&t.year()))
                .map(rfc);
            (delta, format!("{prefix}c{cumulative}"), event_time, true)
        }
        None => {
            let fallback = cfg
                .subagent_unmeasured_charge_usd_cents
                .unwrap_or(cfg.turn_hold_usd_cents);
            // Charged once per family; anything already booked stands.
            let amount = if already == 0 { fallback } else { 0 };
            (amount, format!("{prefix}u"), None, false)
        }
    };
    let unmeasured = !usage_known;

    let now = rt.now();
    if amount == 0 {
        // Nothing new to book. Report the posture without writing.
        let period = period_at(cfg, now)?;
        let admission = ledger.pool_admission_for(&period.pool_id, now, source(cfg))?;
        return Ok(Some(SharedBudgetOutcome::TranscriptCharged {
            reservation_id: None,
            pool_id: None,
            amount_charged_usd_cents: 0,
            cumulative_usd_cents: already,
            already_charged: true,
            executor_kind,
            remaining_usd_cents: admission.map_or_else(
                || i64::try_from(cfg.monthly_cap_usd_cents).unwrap_or(i64::MAX),
                |a| a.remaining(),
            ),
            overrun_usd_cents: admission.map_or(0, |a| a.overrun()),
            usage_known,
            unmeasured,
            unpriced: flags.unpriced,
            transcript_unverified: flags.unverified,
            binding_mismatch: flags.mismatch,
            event_time_clamped: false,
        }));
    }

    let outcome = book_charge(
        ledger,
        rt,
        state,
        BookedCharge {
            session_id,
            agent_id,
            amount_usd_cents: amount,
            key: &key,
            charge_source: ChargeSource::SubagentTranscript,
            event_time: event_time.as_deref(),
            usage_known,
            watermark: None,
        },
    )?;
    Ok(Some(match outcome {
        SharedBudgetOutcome::Charged {
            reservation_id,
            pool_id,
            amount_usd_cents,
            already_charged,
            executor_kind,
            remaining_usd_cents,
            overrun_usd_cents,
            event_time_clamped,
            ..
        } => {
            if unmeasured && !already_charged {
                rt.note(|t| t.unmeasured_charges += 1);
            }
            SharedBudgetOutcome::TranscriptCharged {
                reservation_id: Some(reservation_id),
                pool_id: Some(pool_id),
                amount_charged_usd_cents: if already_charged { 0 } else { amount_usd_cents },
                cumulative_usd_cents: if already_charged {
                    already
                } else {
                    already.saturating_add(amount_usd_cents)
                },
                already_charged,
                executor_kind,
                remaining_usd_cents,
                overrun_usd_cents,
                usage_known,
                unmeasured,
                unpriced: flags.unpriced,
                transcript_unverified: flags.unverified,
                binding_mismatch: flags.mismatch,
                event_time_clamped,
            }
        }
        other => other,
    }))
}

/// Most subagent files one `Stop` sweep will look at.
const MAX_SWEEP_FILES: usize = 64;

/// Charges the not-yet-charged part of every native subagent transcript of
/// `session_id` (HORO-2196). The host writes a subagent's file only when
/// the subagent runs and lags behind its `SubagentStop`, so a subagent's
/// final records are often missing when its own `SubagentStop` charges it.
/// The parent's `Stop` therefore also visits
/// `<transcript_path minus .jsonl>/subagents/agent-<agent_id>.jsonl` and
/// charges each file's delta through the same cumulative-delta logic (same
/// binding: each usage line's `sessionId` must be the parent's and its
/// `agentId` this file's). A file with nothing measurable yet is skipped,
/// not billed the unmeasured fallback. Returns how many files were charged
/// something. Never fails the `Stop`.
pub fn sweep_subagent_transcripts(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
) -> usize {
    sweep_with_budget(ledger, rt, session_id, transcript_path, SWEEP_BYTE_BUDGET).charged
}

/// What one sweep did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SweepReport {
    /// Files charged something.
    pub charged: usize,
    /// Files left for the next `Stop` because the byte budget was spent.
    pub deferred: usize,
}

/// Bytes of subagent files one `Finalize` sweep may read in total. Files
/// past it are deferred to the next `Stop` (counted in
/// `Status.sweep_deferred_files`), so a session with many large subagent
/// transcripts cannot make every `Stop` read gigabytes.
pub const SWEEP_BYTE_BUDGET: u64 = 128 * 1024 * 1024;

/// [`sweep_subagent_transcripts`] with an explicit byte budget.
pub fn sweep_with_budget(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
    byte_budget: u64,
) -> SweepReport {
    use std::os::unix::fs::MetadataExt;

    // One snapshot of the file for the whole sweep, so a mode flip cannot
    // split it (S11f).
    let state = rt.effective().state;
    let Some(stem) = transcript_path.strip_suffix(".jsonl") else {
        return SweepReport::default();
    };
    if !std::path::Path::new(transcript_path).is_absolute() {
        return SweepReport::default();
    }
    let dir = std::path::Path::new(stem).join("subagents");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return SweepReport::default();
    };
    let mut files: Vec<(String, std::path::PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let agent = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
            let valid = !agent.is_empty()
                && agent
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            valid.then(|| (agent.to_string(), e.path()))
        })
        .collect();
    files.sort();
    files.truncate(MAX_SWEEP_FILES);
    let mut charged = 0;
    let mut spent: u64 = 0;
    let mut deferred: u64 = 0;
    let mut processed_any = false;
    for (agent, path) in files {
        let Some(path) = path.to_str() else { continue };
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let stamp = (
            meta.len(),
            i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
        );
        let key = (session_id.to_string(), agent.clone());
        let unchanged = rt
            .sweep_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            == Some(&stamp);
        if unchanged {
            continue;
        }
        // A file is charged against the budget at no more than the most one
        // read can scan, and the first file of every sweep is always
        // processed: a file larger than the whole budget must not be
        // deferred forever.
        let cost = stamp.0.min(BUDGET_SCAN_CAP_BYTES);
        if processed_any && spent.saturating_add(cost) > byte_budget {
            deferred += 1;
            continue;
        }
        processed_any = true;
        spent = spent.saturating_add(cost);
        match charge_transcript_inner(ledger, rt, &state, session_id, Some(&agent), path, true) {
            Ok(Some(SharedBudgetOutcome::TranscriptCharged {
                amount_charged_usd_cents,
                ..
            })) => {
                if amount_charged_usd_cents > 0 {
                    charged += 1;
                }
                remember_swept(rt, key, stamp);
            }
            Ok(None)
            | Ok(Some(SharedBudgetOutcome::Refused {
                reason: SharedBudgetRefusal::GatewayMetered,
            })) => remember_swept(rt, key, stamp),
            // A denial (invalid config) or an error is retried next Stop.
            _ => {}
        }
    }
    if deferred > 0 {
        rt.note(|t| t.sweep_deferred_files += deferred);
    }
    SweepReport {
        charged,
        deferred: deferred as usize,
    }
}

fn remember_swept(rt: &SharedBudgetRuntime, key: (String, String), stamp: (u64, i128)) {
    let mut seen = rt.sweep_seen.lock().unwrap_or_else(|e| e.into_inner());
    if seen.len() >= 4096 {
        seen.clear();
    }
    seen.insert(key, stamp);
}

/// The `SettleTail` flags for the reason a window was not (fully) measured.
fn tail_flags_for(reason: Option<&str>) -> TailFlags {
    match reason {
        None => TailFlags::default(),
        Some("binding_mismatch") => TailFlags {
            mismatch: true,
            unmeasured: true,
            ..TailFlags::default()
        },
        Some("transcript_unverified") => TailFlags {
            unverified: true,
            unmeasured: true,
            ..TailFlags::default()
        },
        Some("unpriced_model") => TailFlags {
            unpriced: true,
            unmeasured: true,
            ..TailFlags::default()
        },
        Some(_) => TailFlags {
            unmeasured: true,
            ..TailFlags::default()
        },
    }
}

/// Handles `SharedBudgetRequest::SettleTail` (HORO-2196) for a
/// client-supplied `(provider, session_id)`. A Codex lane stays inert.
pub fn settle_tail(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
    provider: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    if matches!(rt.effective().state, SharedBudgetFileState::Absent) {
        return Ok(SharedBudgetOutcome::NotConfigured);
    }
    let lane = match admission_lane(session_id, None, provider, false) {
        Ok((_, lane)) => lane,
        Err(outcome) => return Ok(outcome),
    };
    settle_tail_on_lane(ledger, rt, &lane, transcript_path)
}

/// [`settle_tail`] on an already-derived lane key, which is not re-validated
/// as a client identity.
pub fn settle_tail_on_lane(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let state = rt.effective().state;
    if matches!(state, SharedBudgetFileState::Absent) {
        return Ok(SharedBudgetOutcome::NotConfigured);
    }
    if let Err(reason) = validate_lane_key(session_id) {
        return Ok(refused(reason));
    }
    let cfg = match configured(&state) {
        Ok(cfg) => cfg,
        Err(outcome) => return Ok(outcome),
    };
    let cfg = &cfg;
    let now = rt.now();
    let period = period_at(cfg, now)?;
    let admission = ledger.pool_admission_for(&period.pool_id, now, source(cfg))?;
    let posture = |tail: TailFlags,
                   row: Option<(libra_governor_domain::SharedPoolReservationId, String)>,
                   charged: u64,
                   already: bool| {
        let (id, pool) = row.map_or((None, None), |(i, p)| (Some(i), Some(p)));
        SharedBudgetOutcome::TailSettled {
            reservation_id: id,
            pool_id: pool,
            amount_charged_usd_cents: charged,
            already_charged: already,
            remaining_usd_cents: admission.map_or_else(
                || i64::try_from(cfg.monthly_cap_usd_cents).unwrap_or(i64::MAX),
                |a| a.remaining(),
            ),
            overrun_usd_cents: admission.map_or(0, |a| a.overrun()),
            unmeasured: tail.unmeasured,
            unpriced: tail.unpriced,
            transcript_unverified: tail.unverified,
            binding_mismatch: tail.mismatch,
        }
    };

    let holds = ledger.shared_lane_holds(
        &principal(),
        session_id,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    // HORO-2440: a session that ends without a `Stop` still has its turn hold
    // open. Settle it from the transcript exactly as the `Stop` would have,
    // so the unused remainder is released now rather than at the TTL, and a
    // late `Stop` finds nothing to flat-book. Only this raw-id main lane is
    // read or written. An expired hold's capacity was already released, so it
    // books measured spend only.
    if let Some(target) = pending_hold(&holds) {
        let book_flat = target.state == ReservationState::Active && target.expires_at > now;
        let path = Some(transcript_path).filter(|p| !p.trim().is_empty());
        match settle_hold_from_window(
            ledger, rt, &state, session_id, &holds, target, path, book_flat,
        )? {
            WindowOutcome::Settled(TurnSettlement::Settled {
                reservation_id,
                pool_id,
                settled_usd_cents,
                unmeasured_reason,
                ..
            }) => {
                let flags = tail_flags_for(unmeasured_reason);
                let admission = ledger.pool_admission_for(&period.pool_id, now, source(cfg))?;
                return Ok(SharedBudgetOutcome::TailSettled {
                    reservation_id: Some(reservation_id),
                    pool_id: Some(pool_id),
                    amount_charged_usd_cents: settled_usd_cents,
                    already_charged: false,
                    remaining_usd_cents: admission.map_or_else(
                        || i64::try_from(cfg.monthly_cap_usd_cents).unwrap_or(i64::MAX),
                        |a| a.remaining(),
                    ),
                    overrun_usd_cents: admission.map_or(0, |a| a.overrun()),
                    unmeasured: flags.unmeasured,
                    unpriced: flags.unpriced,
                    transcript_unverified: flags.unverified,
                    binding_mismatch: flags.mismatch,
                });
            }
            WindowOutcome::NotBooked { reason } => {
                return Ok(posture(tail_flags_for(reason), None, 0, false));
            }
            // Settled elsewhere between the read and the write: the tail
            // path below finds the lane settled.
            WindowOutcome::Settled(_) => {}
        }
    }
    // `enforcement = gateway` (S11f): a pre-flip hold was settled above; the
    // tail past the watermark is already metered by the gateway.
    if cfg.enforcement == Enforcement::Gateway {
        advance_gateway_mark(ledger, rt, cfg, session_id)?;
        return Ok(refused(SharedBudgetRefusal::GatewayMetered));
    }
    // A tail continues a lane that has settled under this budget. A session
    // that was never admitted, or whose holds never settled, has no
    // watermark to continue from, and charging "everything past nothing"
    // would bill its whole transcript history.
    let has_mark = ledger
        .shared_lane_watermark(
            &principal(),
            session_id,
            None,
            ExecutorKind::AgentAbsent,
            OWNER_POOL_PREFIX,
        )?
        .is_some_and(|m| m.at.is_some());
    let has_settled_hold = holds.iter().any(|h| h.state == ReservationState::Settled);
    if !has_mark && !has_settled_hold {
        return Ok(refused(SharedBudgetRefusal::NoSettledLane));
    }
    // The same lower bound a Stop uses (the mark, else the latest settle
    // time), never the lane's earliest hold: earlier unmeasured settlements
    // were already booked at the hold amount.
    let (after, previous_ids) = lane_window(ledger, session_id, &holds)?
        .ok_or(SharedBudgetError::Internal("a settled lane has no hold"))?;
    let path = std::path::Path::new(transcript_path);
    if !path.is_absolute() {
        return Ok(posture(
            TailFlags {
                unmeasured: true,
                ..TailFlags::default()
            },
            None,
            0,
            false,
        ));
    }
    let counted_ids: HashSet<String> = previous_ids.iter().cloned().collect();
    let observation = observe_priced(
        path,
        ReadMode::ParentWindow {
            after,
            counted_ids: &counted_ids,
            horizon: now + FUTURE_SKEW,
        },
        session_id,
        &cfg.pricing_overrides.table(),
        BUDGET_SCAN_CAP_BYTES,
    );
    let flags = match observation {
        PricedObservation::Priced(window) => {
            let Some(last) = window
                .last_event_time
                .filter(|t| EVENT_YEARS.contains(&t.year()))
            else {
                return Ok(posture(TailFlags::default(), None, 0, false));
            };
            if window.cents == 0 {
                return Ok(posture(TailFlags::default(), None, 0, false));
            }
            rt.note(|t| {
                t.id_less_records += window.id_less_records;
                t.foreign_lines += window.foreign_lines;
            });
            let key = format!("tail:{}|{}|{}", lp(session_id), rfc(after), rfc(last));
            let event_time = rfc(last);
            let mark = SettleWatermark {
                at: Some(last),
                message_ids: merged_ids(&previous_ids, &window.message_ids),
            };
            // The charge and its mark are one ledger transaction.
            let outcome = book_charge(
                ledger,
                rt,
                &state,
                BookedCharge {
                    session_id,
                    agent_id: None,
                    amount_usd_cents: window.cents,
                    key: &key,
                    charge_source: ChargeSource::TurnHold,
                    event_time: Some(&event_time),
                    usage_known: true,
                    watermark: Some(&mark),
                },
            )?;
            return Ok(match outcome {
                SharedBudgetOutcome::Charged {
                    reservation_id,
                    pool_id,
                    already_charged,
                    amount_usd_cents,
                    remaining_usd_cents,
                    overrun_usd_cents,
                    ..
                } => SharedBudgetOutcome::TailSettled {
                    reservation_id: Some(reservation_id),
                    pool_id: Some(pool_id),
                    amount_charged_usd_cents: if already_charged { 0 } else { amount_usd_cents },
                    already_charged,
                    remaining_usd_cents,
                    overrun_usd_cents,
                    unmeasured: false,
                    unpriced: false,
                    transcript_unverified: false,
                    binding_mismatch: false,
                },
                other => other,
            });
        }
        PricedObservation::Unavailable(UsageUnavailable::NoUsageInWindow) => TailFlags::default(),
        PricedObservation::SessionMismatch => {
            rt.note(|t| t.binding_mismatches += 1);
            TailFlags {
                mismatch: true,
                ..TailFlags::default()
            }
        }
        PricedObservation::SessionUnverified => {
            rt.note(|t| t.unverified += 1);
            TailFlags {
                unverified: true,
                unmeasured: true,
                ..TailFlags::default()
            }
        }
        PricedObservation::UnpricedModels(models) => {
            rt.note_unpriced(&models);
            TailFlags {
                unpriced: true,
                unmeasured: true,
                ..TailFlags::default()
            }
        }
        PricedObservation::FutureTimestamp { .. } => {
            rt.note(|t| t.future_timestamps += 1);
            TailFlags {
                unmeasured: true,
                ..TailFlags::default()
            }
        }
        PricedObservation::MalformedUsage | PricedObservation::Unavailable(_) => TailFlags {
            unmeasured: true,
            ..TailFlags::default()
        },
    };
    Ok(posture(flags, None, 0, false))
}

/// Handles `SharedBudgetRequest::TranscriptReady` (HORO-2246): would a
/// `Stop` settlement right now find this turn's usage in the transcript?
///
/// **Read-only by construction**: it takes `&LedgerStore`, writes nothing,
/// and touches no telemetry counter (a poll must not inflate
/// `unmeasured_settlements`, `unverified` and the rest).
///
/// The answer is `ready = false` only when waiting could change what
/// `Finalize` books, which is exactly the two outcomes a host that has not
/// written the transcript yet produces: `Unreadable` (the file does not
/// exist yet, as on the first turn of a session) and `NoUsageInWindow` (a
/// resumed session whose new lines are not appended yet). Every other
/// observation is `ready = true`, genuine problems included (binding
/// mismatch, unverified, unpriced, malformed, future-stamped, scan cap):
/// they settle the same way however long the hook waits, so burning the
/// deadline on them would only delay the hook. A lane with no pending hold
/// has nothing to settle and is ready; so is an invalid file, which settles
/// the hold at its own amount regardless.
pub fn transcript_ready(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
    provider: Option<&str>,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    match rt.effective().state {
        SharedBudgetFileState::Absent => return Ok(SharedBudgetOutcome::NotConfigured),
        SharedBudgetFileState::Invalid(_) => {
            return Ok(SharedBudgetOutcome::TranscriptReadiness { ready: true })
        }
        SharedBudgetFileState::Valid(_) => {}
    }
    let lane = match admission_lane(session_id, None, provider, false) {
        Ok((_, lane)) => lane,
        Err(outcome) => return Ok(outcome),
    };
    transcript_ready_on_lane(ledger, rt, &lane, transcript_path)
}

/// [`transcript_ready`] on an already-derived lane key, which is not
/// re-validated as a client identity.
pub fn transcript_ready_on_lane(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
    transcript_path: &str,
) -> Result<SharedBudgetOutcome, SharedBudgetError> {
    let state = rt.effective().state;
    let cfg = match &state {
        SharedBudgetFileState::Absent => return Ok(SharedBudgetOutcome::NotConfigured),
        SharedBudgetFileState::Invalid(_) => {
            return Ok(SharedBudgetOutcome::TranscriptReadiness { ready: true })
        }
        SharedBudgetFileState::Valid(cfg) => cfg,
    };
    if let Err(reason) = validate_lane_key(session_id) {
        return Ok(refused(reason));
    }
    // A subagent's own transcript is what `SubagentStop` charges, and it is
    // read whole, sidechain records included (HORO-2446). The parent window
    // below drops sidechain records, so it would never call this file ready;
    // and the charge needs no pending hold, so neither does the probe.
    if let Some(agent_id) = subagent_file_agent_id(transcript_path) {
        // `enforcement = gateway` (S11f): nothing charges this file, so there
        // is nothing to wait for.
        if cfg.enforcement == Enforcement::Gateway {
            return Ok(SharedBudgetOutcome::TranscriptReadiness { ready: true });
        }
        if !std::path::Path::new(transcript_path).is_absolute() {
            // The charge never opens a relative path: nothing to wait for.
            return Ok(SharedBudgetOutcome::TranscriptReadiness { ready: true });
        }
        let observation = observe_priced(
            std::path::Path::new(transcript_path),
            ReadMode::WholeFile {
                agent_id: Some(agent_id),
            },
            session_id,
            &cfg.pricing_overrides.table(),
            BUDGET_SCAN_CAP_BYTES,
        );
        return Ok(readiness(&observation));
    }
    let holds = ledger.shared_lane_holds(
        &principal(),
        session_id,
        None,
        ExecutorKind::AgentAbsent,
        OWNER_POOL_PREFIX,
    )?;
    let Some(target) = pending_hold(&holds) else {
        return Ok(SharedBudgetOutcome::TranscriptReadiness { ready: true });
    };
    let (after, previous_ids) =
        lane_window(ledger, session_id, &holds)?.unwrap_or((target.created_at, Vec::new()));
    let counted_ids: HashSet<String> = previous_ids.into_iter().collect();
    let observation = observe_priced(
        std::path::Path::new(transcript_path),
        ReadMode::ParentWindow {
            after,
            counted_ids: &counted_ids,
            horizon: rt.now() + FUTURE_SKEW,
        },
        session_id,
        &cfg.pricing_overrides.table(),
        BUDGET_SCAN_CAP_BYTES,
    );
    Ok(readiness(&observation))
}

/// Not ready only while the file is absent or holds no usage yet; every
/// other observation settles the same way however long the hook waits.
fn readiness(observation: &PricedObservation) -> SharedBudgetOutcome {
    let ready = !matches!(
        observation,
        PricedObservation::Unavailable(
            UsageUnavailable::Unreadable | UsageUnavailable::NoUsageInWindow
        )
    );
    SharedBudgetOutcome::TranscriptReadiness { ready }
}

/// The agent id when the path's final component is exactly
/// `agent-<[A-Za-z0-9_-]+>.jsonl`, the name Claude Code gives a subagent's
/// transcript. A string check; nothing is opened.
fn subagent_file_agent_id(path: &str) -> Option<&str> {
    let name = std::path::Path::new(path).file_name()?.to_str()?;
    let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
    (!id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
    .then_some(id)
}

#[derive(Default)]
struct TailFlags {
    unmeasured: bool,
    unpriced: bool,
    unverified: bool,
    mismatch: bool,
}

/// Counters of a running gateway that `Status` reports (S11f). They live in
/// the gateway's own stats, which the shared-budget runtime cannot see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GatewayCounters {
    pub truncated_settles: u64,
    pub input_bound_violations: u64,
}

/// Handles `SharedBudgetRequest::Status` with no gateway counters (zero).
pub fn status(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
) -> Result<SharedBudgetStatus, SharedBudgetError> {
    status_with_gateway(ledger, rt, GatewayCounters::default())
}

/// Handles `SharedBudgetRequest::Status`.
pub fn status_with_gateway(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
    gateway: GatewayCounters,
) -> Result<SharedBudgetStatus, SharedBudgetError> {
    let loaded = rt.loaded();
    let effective = rt.effective();
    let (config_state, config_invalid_reason) = match &effective.state {
        SharedBudgetFileState::Absent => (SharedBudgetConfigState::Absent, None),
        SharedBudgetFileState::Valid(_) => (SharedBudgetConfigState::Valid, None),
        SharedBudgetFileState::Invalid(reason) => {
            (SharedBudgetConfigState::Invalid, Some(reason.clone()))
        }
    };
    let config_drift = match loaded.drift() {
        ConfigDrift::None => SharedBudgetConfigDrift::None,
        ConfigDrift::Changed => SharedBudgetConfigDrift::Changed,
        ConfigDrift::Appeared => SharedBudgetConfigDrift::Appeared,
        ConfigDrift::Removed => SharedBudgetConfigDrift::Removed,
        ConfigDrift::Unreadable => SharedBudgetConfigDrift::Unreadable,
    };
    let mut report = SharedBudgetStatus {
        basis: SHARED_BUDGET_BASIS.to_string(),
        guarantee: SHARED_BUDGET_GUARANTEE.to_string(),
        scope: SHARED_BUDGET_SCOPE.to_string(),
        config_state,
        config_invalid_reason,
        config_drift,
        config_changed_since_start: effective.changed_since_start,
        config_path: loaded.path.as_ref().map(|p| p.display().to_string()),
        config_permissions_note: loaded.permissions_note(),
        config: None,
        clock_anomaly: false,
        future_pool_detected: None,
        period: None,
        pool_exists: false,
        capacity_known: false,
        used_usd_cents: 0,
        reserved_usd_cents: 0,
        remaining_usd_cents: None,
        executors: Vec::new(),
        warnings: Vec::new(),
        unpriced_models: Vec::new(),
        transcript_binding_mismatches: 0,
        transcript_unverified: 0,
        unmeasured_settlements: 0,
        unmeasured_charges: 0,
        id_less_records: 0,
        foreign_lines: 0,
        sweep_deferred_files: 0,
        future_timestamp_settlements: 0,
        enforcement: SHARED_BUDGET_ENFORCEMENT_HOOKS.to_string(),
        gateway_in_flight: 0,
        truncated_settles: 0,
        input_bound_violations: 0,
        unrouted_sessions: 0,
        orphans_booked: 0,
        enterprise: None,
    };
    {
        let t = rt.telemetry.lock().unwrap_or_else(|e| e.into_inner());
        report.unpriced_models = t.unpriced_models.iter().cloned().collect();
        report.transcript_binding_mismatches = t.binding_mismatches;
        report.transcript_unverified = t.unverified;
        report.unmeasured_settlements = t.unmeasured_settlements;
        report.unmeasured_charges = t.unmeasured_charges;
        report.id_less_records = t.id_less_records;
        report.foreign_lines = t.foreign_lines;
        report.sweep_deferred_files = t.sweep_deferred_files;
        report.future_timestamp_settlements = t.future_timestamps;
        report.unrouted_sessions = t.unrouted_sessions.len() as u64;
        report.orphans_booked = t.orphans_booked;
    }
    let SharedBudgetFileState::Valid(cfg) = &effective.state else {
        return Ok(report);
    };
    if cfg.enforcement == Enforcement::Gateway {
        report.enforcement = SHARED_BUDGET_ENFORCEMENT_GATEWAY.to_string();
        report.guarantee = SHARED_BUDGET_GUARANTEE_GATEWAY.to_string();
        report.truncated_settles = gateway.truncated_settles;
        report.input_bound_violations = gateway.input_bound_violations;
    }
    report.enterprise = enterprise_budget::status_view(ledger, rt)?;
    report.config = Some(SharedBudgetConfigView {
        monthly_cap_usd_cents: cfg.monthly_cap_usd_cents,
        time_zone: cfg.time_zone.as_str().to_string(),
        turn_hold_usd_cents: cfg.turn_hold_usd_cents,
        soft_limit_per_session_usd_cents: cfg.soft_limits.per_session_usd_cents,
        soft_limit_per_agent_usd_cents: cfg.soft_limits.per_agent_usd_cents,
        subagent_unmeasured_charge_usd_cents: cfg.subagent_unmeasured_charge_usd_cents,
        pricing_override_count: cfg.pricing_overrides.len() as u64,
    });
    let now = rt.now();
    let period = period_at(cfg, now)?;
    let later = later_pool(ledger, &period)?;
    report.clock_anomaly = later.is_some();
    report.future_pool_detected = later.map(|p| {
        p.0.strip_prefix(OWNER_POOL_PREFIX)
            .unwrap_or(&p.0)
            .to_string()
    });
    report.period = Some(SharedBudgetPeriod {
        pool_id: period.pool_id.0.clone(),
        start: rfc(period.start),
        end: rfc(period.end),
    });
    // Capacity is the configured cap whether or not the pool exists yet.
    report.capacity_known = true;
    report.remaining_usd_cents = Some(i64::try_from(cfg.monthly_cap_usd_cents).unwrap_or(i64::MAX));
    if let Some(admission) = ledger.pool_admission_for(&period.pool_id, now, source(cfg))? {
        report.pool_exists = true;
        report.capacity_known = admission.capacity_known;
        report.gateway_in_flight =
            ledger.count_active_gateway_holds(&period.pool_id, &principal(), now)?;
        // Totals and per-executor rows come from one ledger snapshot, so the
        // table always sums to the figures reported beside it.
        let executors = ledger.shared_pool_executor_usage(&period.pool_id)?;
        report.used_usd_cents = executors.total_used;
        report.reserved_usd_cents = executors.total_reserved;
        let remaining = i128::from(cfg.monthly_cap_usd_cents)
            - i128::from(executors.total_used)
            - i128::from(executors.total_reserved);
        report.remaining_usd_cents =
            Some(remaining.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64);
        report.warnings = soft_warnings(&executors, &cfg.soft_limits, None);
        report.executors = executors
            .executors
            .into_iter()
            .map(|e| SharedBudgetExecutorRow {
                session_id: e.session_id,
                agent_id: e.agent_id,
                executor_kind: e.executor_kind,
                used_usd_cents: e.used,
                reserved_usd_cents: e.reserved,
            })
            .collect();
    }
    Ok(report)
}

/// Tool-event heartbeat: renews every active, unexpired local-budget hold
/// of `session_id` in the current period's pool, whichever lane it belongs
/// to (a tool event carries no agent id, so the lane cannot be preferred). Returns how many were renewed. Does nothing -- not even a
/// ledger read -- unless a valid shared-budget file is loaded.
/// `session_id` is the lane key, already derived by [`client_lane`].
pub fn heartbeat(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    session_id: &str,
) -> Result<usize, SharedBudgetError> {
    let state = rt.effective().state;
    let SharedBudgetFileState::Valid(cfg) = &state else {
        return Ok(0);
    };
    if validate_lane_key(session_id).is_err() {
        return Ok(0);
    }
    let now = rt.now();
    let period = period_at(cfg, now)?;
    let mut renewed = 0;
    // Only the current period's holds: an earlier period's hold clears by
    // settling or by its own expiry, and a tool event in a later month is
    // not evidence that last month's turn is still running.
    for hold in
        ledger.active_shared_holds_for_session(&principal(), session_id, OWNER_POOL_PREFIX, now)?
    {
        if hold.pool_id != period.pool_id {
            continue;
        }
        if matches!(
            ledger.renew_shared(hold.id, &principal(), session_id, now, HOLD_TTL_SECS)?,
            SharedPoolRenewOutcome::Renewed(_)
        ) {
            renewed += 1;
        }
    }
    Ok(renewed)
}

// ---- Governor-held gateway primitives (S11d) ----
//
// The gateway reserves worst-case spend before forwarding a request and
// settles it afterwards, one pool row per request. These are the daemon-side
// primitives only; nothing calls them until the gateway is wired to the
// shared budget (S11e). Rows are attributed `unattributed` with charge source
// `gateway`, and priced with the shared-budget table (the pinned prices plus
// the file's `pricing_overrides`) on both sides, so the gateway config's
// overrides never apply to a shared row.

/// Longest session id or idempotency key a gateway call accepts (bytes).
/// Both come from a request on a local socket and are stored verbatim.
const MAX_GATEWAY_FIELD_BYTES: usize = 256;

const GATEWAY_KEY_PREFIX: &str = "gw:";

/// The idempotency key of one gateway request's pool row. `boot_id` names
/// the gateway process, so the startup orphan sweep can tell a previous
/// process's rows from the current one's; the gateway generates it once at
/// start (S11e). Both parts must be non-empty ASCII graphic characters (no
/// whitespace or control characters) and `boot_id` may not contain `:`;
/// otherwise there is no key (`None`) and [`gateway_reserve`] refuses it.
pub fn gateway_key(boot_id: &str, request_id: &str) -> Option<String> {
    let prefix = gateway_boot_prefix(boot_id)?;
    key_part_is_valid(request_id).then(|| format!("{prefix}{request_id}"))
}

/// The `gw:<boot_id>:` prefix every row of one gateway process shares.
fn gateway_boot_prefix(boot_id: &str) -> Option<String> {
    (key_part_is_valid(boot_id) && !boot_id.contains(':'))
        .then(|| format!("{GATEWAY_KEY_PREFIX}{boot_id}:"))
}

/// Keys are stored verbatim and appear in logs, so a part may not carry
/// whitespace, control or non-ASCII characters.
fn key_part_is_valid(part: &str) -> bool {
    !part.is_empty() && part.chars().all(|c| c.is_ascii_graphic())
}

fn gateway_key_is_valid(key: &str) -> bool {
    key.len() <= MAX_GATEWAY_FIELD_BYTES
        && key
            .strip_prefix(GATEWAY_KEY_PREFIX)
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(boot_id, request_id)| {
                key_part_is_valid(boot_id) && key_part_is_valid(request_id)
            })
}

/// One request to reserve against the monthly cap. The daemon prices the
/// worst case itself, from the body size and image count, so the gateway
/// never supplies an amount.
pub struct GatewayReserveRequest<'a> {
    pub session_id: &'a str,
    pub model: &'a str,
    /// The request body's size excluding inline base64 `source.data`
    /// payloads, which `image_count` covers (see `hard_input_upper_bound`).
    pub body_bytes: usize,
    pub max_tokens: Option<u64>,
    pub image_count: usize,
    /// The body asks for anything but standard speed (fast mode is 2x).
    pub fast_requested: bool,
    /// `gw:<boot_id>:<request_id>`, built by [`gateway_key`].
    pub key: &'a str,
    pub ttl_secs: u64,
}

/// A granted gateway hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayHold {
    pub reservation_id: SharedPoolReservationId,
    pub pool_id: String,
    pub reserved_usd_cents: u64,
    /// The input-token ceiling the reservation assumed. Pass it back to
    /// [`gateway_settle`] so an overrun of it is detected.
    pub input_bound_tokens: u64,
    /// The model and `max_tokens` the reservation was priced with. Pass both
    /// back to [`gateway_settle`] unchanged.
    pub model: String,
    pub max_tokens: u64,
    pub remaining_usd_cents: i64,
    /// The key was already granted (a gateway-internal retry); nothing new
    /// was reserved.
    pub replayed: bool,
}

/// Why a gateway reserve wrote nothing and granted nothing.
#[derive(Debug, Clone, PartialEq)]
pub enum GatewayRefusal {
    /// No shared-budget file.
    NotConfigured,
    ConfigInvalid(String),
    /// The file is valid but does not ask for `enforcement = gateway`.
    NotGatewayEnforced,
    /// A pool of a later period than the clock's exists.
    ClockAnomaly {
        later_pool: String,
    },
    Identity(SharedBudgetRefusal),
    SessionIdTooLong,
    /// Not shaped `gw:<boot_id>:<request_id>`, or over the length cap.
    InvalidKey,
    /// No finite, priceable worst case exists for the request.
    Unenforceable(EnforcementGap),
    CapExhausted {
        remaining_usd_cents: i64,
    },
    /// The key already names a different row, such as a charge, or a hold of
    /// a different session or size.
    KeyConflict,
    /// The key names a hold that is no longer active (released, settled or
    /// booked on expiry). A request needs a fresh key; replaying the old one
    /// would grant a hold that holds nothing.
    KeyNotActive,
    PoolUnitMismatch,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GatewayReserveOutcome {
    Granted(GatewayHold),
    Refused(GatewayRefusal),
}

fn gateway_refused(refusal: GatewayRefusal) -> Result<GatewayReserveOutcome, SharedBudgetError> {
    Ok(GatewayReserveOutcome::Refused(refusal))
}

/// Reserves the worst case of one request against the current period's pool.
///
/// Refuses, writing nothing, unless the shared-budget file is valid and asks
/// for `enforcement = gateway`, the identity and key are usable, no pool of a
/// later period exists, and the request has a priceable worst case. Only then
/// does it create the period's pool, sweep expired holds (a gateway hold that
/// expired unsettled is booked, not freed) and reserve atomically. The pool
/// and the sweep may therefore write before a `CapExhausted` refusal; that
/// booking is intended and independent of the refused request.
pub fn gateway_reserve(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    req: &GatewayReserveRequest<'_>,
) -> Result<GatewayReserveOutcome, SharedBudgetError> {
    let cfg = match rt.effective().state {
        SharedBudgetFileState::Absent => return gateway_refused(GatewayRefusal::NotConfigured),
        SharedBudgetFileState::Invalid(reason) => {
            return gateway_refused(GatewayRefusal::ConfigInvalid(reason))
        }
        SharedBudgetFileState::Valid(cfg) => cfg,
    };
    if cfg.enforcement != Enforcement::Gateway {
        return gateway_refused(GatewayRefusal::NotGatewayEnforced);
    }
    if let Err(refusal) = validate_identity(req.session_id, None) {
        return gateway_refused(GatewayRefusal::Identity(refusal));
    }
    if req.session_id.len() > MAX_GATEWAY_FIELD_BYTES {
        return gateway_refused(GatewayRefusal::SessionIdTooLong);
    }
    if !gateway_key_is_valid(req.key) {
        return gateway_refused(GatewayRefusal::InvalidKey);
    }
    let now = rt.now();
    let period = period_at(&cfg, now)?;
    if let Some(later) = later_pool(ledger, &period)? {
        return gateway_refused(GatewayRefusal::ClockAnomaly {
            later_pool: later.0,
        });
    }
    let input_bound_tokens = hard_input_upper_bound(req.body_bytes, req.image_count);
    let worst = match worst_case_usd_reservation(
        input_bound_tokens,
        req.max_tokens,
        req.model,
        req.fast_requested,
        &cfg.pricing_overrides.table(),
    ) {
        Ok(ResourceAmount::UsdCents(cents)) => u64::try_from(cents)
            .map_err(|_| SharedBudgetError::Internal("a worst-case reservation is negative"))?,
        Ok(_) => {
            return Err(SharedBudgetError::Internal(
                "a USD reservation priced in another kind",
            ))
        }
        Err(gap) => return gateway_refused(GatewayRefusal::Unenforceable(gap)),
    };

    ensure_period_pool(ledger, &period.pool_id, &cfg, now)?;
    ledger.expire_stale_shared_pool_reservations(now)?;
    let outcome = ledger.reserve_shared_metered(MeteredReserveRequest {
        base: SharedPoolReserveRequest {
            pool_id: &period.pool_id,
            principal_id: &principal(),
            session_id: req.session_id,
            amount: worst,
            unit: &QuotaUnit::UsdCents,
            idempotency_key: req.key,
            now,
            ttl_secs: req.ttl_secs,
            attribution: ExecutorAttribution::unattributed(Some(ChargeSource::Gateway)),
        },
        session_cap: None,
        capacity_source: source(&cfg),
    });
    let (hold, replayed) = match outcome {
        Ok(MeteredReserveOutcome::Granted(hold)) => (hold, false),
        Ok(MeteredReserveOutcome::AlreadyGranted(hold)) => {
            // The ledger replays a same-key row in any state. Only a live
            // hold of this session and size is a retry; anything else would
            // "grant" capacity that is not held.
            if hold.state != ReservationState::Active {
                return gateway_refused(GatewayRefusal::KeyNotActive);
            }
            if hold.amount != worst || hold.session_id != req.session_id {
                return gateway_refused(GatewayRefusal::KeyConflict);
            }
            (hold, true)
        }
        Ok(MeteredReserveOutcome::Insufficient { admission, .. }) => {
            return gateway_refused(GatewayRefusal::CapExhausted {
                remaining_usd_cents: admission.remaining(),
            })
        }
        Ok(MeteredReserveOutcome::NoPool) => {
            return Err(SharedBudgetError::Internal(
                "pool missing right after creation",
            ))
        }
        Ok(MeteredReserveOutcome::SnapshotUnusable(_))
        | Ok(MeteredReserveOutcome::SessionCapExceeded { .. }) => {
            return Err(SharedBudgetError::Internal(
                "a locally configured cap consulted a provider snapshot or session cap",
            ))
        }
        Err(LedgerError::QuotaUnitMismatch { .. }) => {
            return gateway_refused(GatewayRefusal::PoolUnitMismatch)
        }
        Err(LedgerError::SharedPoolKeyConflict) => {
            return gateway_refused(GatewayRefusal::KeyConflict)
        }
        Err(e) => return Err(e.into()),
    };
    Ok(GatewayReserveOutcome::Granted(GatewayHold {
        reservation_id: hold.id,
        remaining_usd_cents: remaining_of(ledger, &hold.pool_id, &cfg, now)?,
        pool_id: hold.pool_id.0,
        reserved_usd_cents: hold.amount,
        input_bound_tokens,
        model: req.model.to_string(),
        max_tokens: req.max_tokens.unwrap_or_default(),
        replayed,
    }))
}

/// What a gateway call found at a reservation id.
enum GatewayRow {
    Missing,
    /// A row, but not a gateway hold of the local budget: never touched.
    Foreign,
    Hold(Box<SharedPoolReservation>),
}

/// Looks up `id`, accepting only a local-budget row the gateway wrote, so
/// that no gateway call can settle, release or renew a turn hold.
fn gateway_row(
    ledger: &LedgerStore,
    id: SharedPoolReservationId,
) -> Result<GatewayRow, SharedBudgetError> {
    Ok(match ledger.get_shared_reservation(id)? {
        None => GatewayRow::Missing,
        Some(row)
            if row.charge_source == Some(ChargeSource::Gateway)
                && row.principal_id == principal()
                && row.pool_id.0.starts_with(POOL_PREFIX) =>
        {
            GatewayRow::Hold(Box::new(row))
        }
        Some(_) => GatewayRow::Foreign,
    })
}

/// What the gateway observed of one finished request (S11b inputs).
///
/// `model`, `max_tokens` and `input_bound_tokens` must be the ones the
/// reservation was priced with ([`GatewayHold`] returns them); the daemon
/// prices the S11b amount from whatever it is given.
pub struct GatewaySettleRequest<'a> {
    pub reservation_id: SharedPoolReservationId,
    pub observed: Option<ObservedUsage>,
    pub completed_cleanly: bool,
    pub saw_message_start: bool,
    pub model: &'a str,
    pub max_tokens: u64,
    /// [`GatewayHold::input_bound_tokens`] of the reservation.
    pub input_bound_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewaySettleOutcome {
    Settled {
        /// What the row now counts against the cap.
        booked_usd_cents: u64,
        reserved_usd_cents: u64,
        /// Whether the booked amount is the provider's own figure.
        usage_known: bool,
        flags: SettleFlags,
        /// Booked above the reservation; recorded unclamped.
        overrun_usd_cents: Option<u64>,
    },
    /// The row was already settled, released or expired and booked.
    AlreadyFinal,
    NotFound,
    /// The id names a row that is not a gateway hold.
    NotGatewayHold,
}

/// Settles one gateway hold. The amount is the S11b rule priced with the
/// shared-budget table and the reserved amount read from the row itself.
///
/// If the file is no longer valid when the request ends, nothing can be
/// priced, so the row is booked at its reservation, marked unknown. A request
/// that is not fully measured books exactly its S11b amount, marked unknown.
pub fn gateway_settle(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    req: &GatewaySettleRequest<'_>,
) -> Result<GatewaySettleOutcome, SharedBudgetError> {
    let reserved = match gateway_row(ledger, req.reservation_id)? {
        GatewayRow::Missing => return Ok(GatewaySettleOutcome::NotFound),
        GatewayRow::Foreign => return Ok(GatewaySettleOutcome::NotGatewayHold),
        GatewayRow::Hold(row) => row.amount,
    };
    let (priced, usage_known, flags) = match rt.effective().state {
        SharedBudgetFileState::Valid(cfg) => settle_amount_for(
            req.observed,
            req.completed_cleanly,
            req.saw_message_start,
            ResourceAmount::UsdCents(i64::try_from(reserved).unwrap_or(i64::MAX)),
            req.max_tokens,
            req.input_bound_tokens,
            ResourceKind::Usd,
            req.model,
            &cfg.pricing_overrides.table(),
        ),
        _ => (
            ResourceAmount::UsdCents(i64::try_from(reserved).unwrap_or(i64::MAX)),
            false,
            SettleFlags::default(),
        ),
    };
    let priced = match priced {
        ResourceAmount::UsdCents(cents) => u64::try_from(cents).unwrap_or(reserved),
        _ => reserved,
    };
    match ledger.settle_shared_marked(req.reservation_id, priced, usage_known, rt.now())? {
        SharedPoolSettleOutcome::Settled {
            reservation,
            overrun,
            ..
        } => Ok(GatewaySettleOutcome::Settled {
            booked_usd_cents: reservation.settled_amount.unwrap_or(reserved),
            reserved_usd_cents: reserved,
            usage_known: reservation.usage_known == Some(true),
            flags,
            overrun_usd_cents: overrun,
        }),
        SharedPoolSettleOutcome::AlreadyFinal(_) => Ok(GatewaySettleOutcome::AlreadyFinal),
        SharedPoolSettleOutcome::NotFound => Ok(GatewaySettleOutcome::NotFound),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayReleaseOutcome {
    Released,
    AlreadyFinal,
    NotFound,
    NotGatewayHold,
}

/// Releases a gateway hold unspent, for a request that never reached the
/// provider or that the provider did not bill.
pub fn gateway_release(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    id: SharedPoolReservationId,
) -> Result<GatewayReleaseOutcome, SharedBudgetError> {
    match gateway_row(ledger, id)? {
        GatewayRow::Missing => return Ok(GatewayReleaseOutcome::NotFound),
        GatewayRow::Foreign => return Ok(GatewayReleaseOutcome::NotGatewayHold),
        GatewayRow::Hold(_) => {}
    }
    Ok(match ledger.release_shared(id, rt.now())? {
        SharedPoolReleaseOutcome::Released(_) => GatewayReleaseOutcome::Released,
        SharedPoolReleaseOutcome::AlreadyFinal(_) => GatewayReleaseOutcome::AlreadyFinal,
        SharedPoolReleaseOutcome::NotFound => GatewayReleaseOutcome::NotFound,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayRenewOutcome {
    Renewed,
    /// The hold is no longer active, or already past its expiry.
    Refused,
    NotFound,
    NotGatewayHold,
}

/// Extends a live gateway hold to `now + ttl_secs`, for a stream that
/// outlasts its first lease. A failed renewal is not an error: the hold is
/// then booked on expiry rather than freed, which is the safe direction.
pub fn gateway_renew(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    id: SharedPoolReservationId,
    ttl_secs: u64,
) -> Result<GatewayRenewOutcome, SharedBudgetError> {
    let session_id = match gateway_row(ledger, id)? {
        GatewayRow::Missing => return Ok(GatewayRenewOutcome::NotFound),
        GatewayRow::Foreign => return Ok(GatewayRenewOutcome::NotGatewayHold),
        GatewayRow::Hold(row) => row.session_id,
    };
    Ok(
        match ledger.renew_shared(id, &principal(), &session_id, rt.now(), ttl_secs)? {
            SharedPoolRenewOutcome::Renewed(_) => GatewayRenewOutcome::Renewed,
            SharedPoolRenewOutcome::Refused(_) => GatewayRenewOutcome::Refused,
            SharedPoolRenewOutcome::NotFound => GatewayRenewOutcome::NotFound,
        },
    )
}

/// Books every gateway hold a previous gateway process left active at its
/// reservation (a crash cannot be told from a request still in flight, and
/// the safe direction is to count it). Run at daemon start, whether or not
/// the gateway is enabled. `boot_id` is the current process's, whose rows are
/// kept. Returns the rows booked.
pub fn gateway_orphans_at_start(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    boot_id: &str,
) -> Result<Vec<SharedPoolReservation>, SharedBudgetError> {
    let prefix = gateway_boot_prefix(boot_id).ok_or(SharedBudgetError::Internal(
        "a gateway boot id is empty or contains ':'",
    ))?;
    let booked = ledger.settle_orphaned_gateway_holds(&prefix, rt.now())?;
    rt.note(|t| t.orphans_booked += booked.len() as u64);
    Ok(booked)
}
