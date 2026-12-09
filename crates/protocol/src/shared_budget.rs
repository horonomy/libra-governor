//! Local monthly shared-budget IPC (HORO-2195, ADR-0026).
//!
//! A locally configured monthly USD hard cap shared by every participating
//! session and agent on this host. Admission is refuse-before-spend at
//! prompt admission and cooperative: in-turn spend is visible only after
//! the fact, so spend can overshoot the hold. The labels on
//! [`SharedBudgetStatus`] say exactly that and must not be strengthened.
//!
//! Amounts are Libra-accounted, list-price-equivalent USD cents at the
//! pinned pricing version -- never the provider's bill.
//!
//! The generic `MeteredPool` request refuses the `local-budget` owner;
//! only [`SharedBudgetRequest`] may mutate that pool.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use libra_governor_domain::sync_record::SyncGuarantee;
use libra_governor_domain::{ChargeSource, ExecutorKind, SharedPoolReservationId};

/// What a [`SharedBudgetStatus`] amount means.
pub const SHARED_BUDGET_BASIS: &str = "libra-accounted-usd-list-price-equivalent";
/// What kind of limit this is: refused before spend, but not a hard cap.
pub const SHARED_BUDGET_GUARANTEE: &str = "admission-bounded-cooperative";
/// What kind of limit `enforcement = "gateway"` is (S11). It holds only for
/// requests routed through the Libra gateway; unrouted spend is not counted,
/// and it is not a provider-bill guarantee. Never say "hard cap" without both
/// qualifiers "modelled worst case" and "gateway-routed".
pub const SHARED_BUDGET_GUARANTEE_GATEWAY: &str = "gateway-reserved-modelled-worst-case";
/// What kind of limit an enterprise budget authority gives (ADR-0027). Not a
/// hard cap: in-turn overshoot and spend that bypasses Libra are not stopped.
pub const SHARED_BUDGET_GUARANTEE_ENTERPRISE: &str =
    "admission-bounded-cooperative-authority-reserved";
/// The sync record's `guarantee` for a [`SharedBudgetStatus`] `guarantee` label
/// (ADR-0028 D5: passed through, never upgraded). A label this build does not
/// know maps to `unknown`, never to a stronger value.
pub fn sync_guarantee_for_label(label: &str) -> SyncGuarantee {
    match label {
        SHARED_BUDGET_GUARANTEE => SyncGuarantee::AdmissionBoundedCooperative,
        SHARED_BUDGET_GUARANTEE_GATEWAY => SyncGuarantee::GatewayReservedModelledWorstCase,
        SHARED_BUDGET_GUARANTEE_ENTERPRISE => {
            SyncGuarantee::AdmissionBoundedCooperativeAuthorityReserved
        }
        _ => SyncGuarantee::Unknown,
    }
}

/// The `enforcement` a [`SharedBudgetStatus`] reports when the hooks book spend.
pub const SHARED_BUDGET_ENFORCEMENT_HOOKS: &str = "hooks";
/// The `enforcement` a [`SharedBudgetStatus`] reports when the gateway books
/// spend and the hooks book nothing.
pub const SHARED_BUDGET_ENFORCEMENT_GATEWAY: &str = "gateway";
/// Whose spend the budget can see.
pub const SHARED_BUDGET_SCOPE: &str = "this-host-this-os-user";

/// One request a client may send over the shared-budget IPC (embedded in
/// [`crate::Request::SharedBudget`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SharedBudgetRequest {
    /// Admit one turn of an executor lane `(session_id, agent_id | none)`.
    /// A lane holds at most one active hold: a second `Admit` for a lane
    /// with an unexpired hold reuses (renews) it rather than reserving
    /// again, because `Stop` does not fire on interrupt. A missing
    /// `agent_id` means the session's main executor, never a root agent.
    Admit {
        session_id: String,
        agent_id: Option<String>,
        /// Makes a retried `Admit` idempotent. When absent a fresh nonce
        /// is used.
        prompt_id: Option<String>,
        /// The host this lane belongs to. Absent or `"claude-code"` is the
        /// Claude Code lane and serializes to exactly the v24 bytes; any
        /// other provider is never mapped onto a Claude lane (HORO-2281).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Cheap read for tool-time checks: remaining budget and state only.
    /// Never creates a pool and never reserves.
    Check {
        session_id: String,
        agent_id: Option<String>,
        /// See [`SharedBudgetRequest::Admit`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Record spend that already happened (a subagent's transcript usage,
    /// for example) as settled spend attributed to an executor. Never
    /// refused for lack of capacity: the money is already spent.
    ///
    /// Booked to the period of `event_time` (RFC 3339) when given,
    /// otherwise to the pool of the session's latest hold, otherwise to
    /// the current period. With no `agent_id` the row is `unattributed`
    /// for a `subagent_transcript` charge (a subagent whose id is unknown)
    /// and the session's main executor otherwise.
    ChargeAgent {
        session_id: String,
        agent_id: Option<String>,
        amount_usd_cents: u64,
        idempotency_key: String,
        charge_source: ChargeSource,
        event_time: Option<String>,
        /// See [`SharedBudgetRequest::Admit`]. Absent keeps the Claude lane
        /// and the v24 bytes (HORO-2282).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Charge a subagent's own transcript (HORO-2196). The daemon reads
    /// `agent_transcript_path` itself (the caller supplies a path, never an
    /// amount), prices the file's usage cumulatively and books only the
    /// part not yet charged for this `(session, agent)`, so a repeated
    /// `SubagentStop` never double-charges and a later, larger transcript
    /// charges only the difference. An unreadable, over-cap, unpriced or
    /// unverifiable transcript is never silently omitted: a conservative
    /// fallback amount is charged once instead, flagged `unmeasured`.
    ///
    /// With no `agent_id` the row is `unattributed` and the daemon never
    /// invents an id.
    ChargeAgentTranscript {
        session_id: String,
        agent_id: Option<String>,
        agent_transcript_path: String,
    },
    /// Settle the tail of a session's main transcript (HORO-2196): the
    /// records past the lane's watermark that no `Stop` has counted yet
    /// (the host flushes its transcript asynchronously, so the final
    /// message of a session is often not in the file at the last `Stop`).
    /// Meant for `SessionEnd`. Charged as a settled `agent_absent` row
    /// (`charge_source = turn_hold`, `usage_known = true`) with the same
    /// session binding, de-duplication and watermark as a `Stop`
    /// settlement; idempotent. When the lane still has an unsettled turn
    /// hold (a session that ended without a `Stop`, HORO-2440), that hold is
    /// settled first, as a `Stop` would: measured when readable, the flat
    /// hold with `usage_known = false` otherwise, measured spend only for an
    /// expired hold. Otherwise nothing is charged when nothing is
    /// measurable: a tail has no hold to fall back to.
    SettleTail {
        session_id: String,
        transcript_path: String,
        /// See [`SharedBudgetRequest::Admit`]. Absent keeps the Claude lane
        /// and the v24 bytes (HORO-2282).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Is the host's transcript for this session's pending turn readable
    /// yet? (HORO-2246.) Claude Code writes its transcript asynchronously,
    /// about 70 ms after the `Stop` hook is dispatched on 2.1.306, so a
    /// `Stop` settlement that reads at once usually finds nothing and books
    /// the flat turn hold. The `Stop` hook polls this, one short connection
    /// per probe, and sends `Finalize` once it answers ready or its own
    /// deadline passes. **Strictly read-only**: no ledger write, no
    /// telemetry counter, and it never denies. It exists so that the daemon,
    /// which alone binds, windows and prices a transcript, also owns the
    /// definition of "ready"; the hook never opens the file.
    TranscriptReady {
        session_id: String,
        transcript_path: String,
        /// See [`SharedBudgetRequest::Admit`]. Absent keeps the Claude lane
        /// and the v24 bytes (HORO-2282).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    /// Settle one Codex turn's hold from its rollout (HORO-2283), sent by the
    /// Codex `Stop` hook. Codex-only: there is no `provider` field, and the
    /// daemon answers `not_configured` and writes nothing unless the Codex
    /// marker file exists. `turn_id` is the hook's `turn_id`, the same value
    /// `Admit` received as `prompt_id`. The daemon opens `transcript_path`
    /// itself; the hook never does.
    SettleTurn {
        session_id: String,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript_path: Option<String>,
    },
    /// Read-only budget posture.
    Status {},
    /// One bounded enterprise reconciler pass (contract section 5): the
    /// answer is [`SharedBudgetOutcome::Reconciled`], or `NotConfigured`
    /// when no `enterprise` block is in force. With no limits given the pass
    /// may make up to 8 connector calls with no wall-clock bound, so it can
    /// hold the daemon's serial accept loop for as long as they take; the
    /// periodic tick passes small limits. The daemon clamps `max_calls` to
    /// 1..=8 and `wall_ms` to 30 s.
    Reconcile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_calls: Option<u32>,
        /// Stop starting new calls after this long; a call already running
        /// finishes, and the first call is always allowed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wall_ms: Option<u64>,
    },
}

/// What one enterprise reconciler pass did and what it left owed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseReconcileReport {
    /// Connector calls the pass made.
    pub calls: u64,
    /// Mirror ops the authority acknowledged.
    pub acked: u64,
    /// In-doubt reserves resolved by `get` (and `release` when granted).
    pub resolved: u64,
    /// Mirror ops finally refused in this pass.
    pub rejected: u64,
    /// Calls that failed and were left to back off.
    pub failed: u64,
    /// Mirror ops the journal refused to record.
    pub refused: u64,
    /// Why the pass stopped early (`circuit_open` or a registration cause).
    pub paused: Option<String>,
    /// `in_doubt` reserves still unresolved after the pass. Meaningless (zero)
    /// when `paused` names an unusable registration: nothing could be read.
    pub in_doubt: u64,
    /// Every `rejected` op on the journal (an operator-visible conflict).
    /// Meaningless (zero) when `paused` names an unusable registration.
    pub rejected_total: u64,
    /// Mirror ops still owed to the authority, due or backing off.
    /// Meaningless (zero) when `paused` names an unusable registration.
    pub backlog: u64,
    pub breaker_open: bool,
}

/// Why an `Admit` or `Check` was denied (nothing is charged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedBudgetDenyReason {
    /// A shared-budget file exists but is invalid.
    ConfigInvalid,
    /// A pool of a later period than the clock's current one exists.
    ClockAnomaly,
    /// Remaining budget is below the turn hold.
    CapExhausted,
    /// `enforcement = "gateway"` but the daemon runs no `governor_held`
    /// gateway, so nothing would meter the prompt's spend. Fails closed.
    GatewayUnavailable,
    /// The enterprise budget authority refused the hold (ADR-0027). The
    /// detail names the authority's code, never its raw payload.
    AuthorityDenied,
    /// The enterprise budget authority could not give a trustworthy answer
    /// (outage, timeout, open circuit, no acknowledged hold). Fails closed.
    AuthorityUnavailable,
}

/// Why a request was refused as malformed or inconsistent (nothing is
/// charged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedBudgetRefusal {
    EmptySessionId,
    /// The session id uses the reserved `execution-owner-v1:` prefix.
    ReservedSessionScope,
    /// `agent_id` is present but empty.
    InvalidAgentId,
    /// `provider` names a host the budget does not serve. Never mapped onto
    /// another provider's lane (HORO-2281).
    UnsupportedProvider,
    InvalidAmount,
    /// One charge above ten times the monthly cap, or one that would push
    /// the pool's total past the range the ledger can add safely.
    AmountTooLarge,
    InvalidIdempotencyKey,
    /// `event_time` is not RFC 3339.
    InvalidEventTime,
    /// The idempotency key already names a different charge or a hold. Also
    /// returned for an `Admit` whose `prompt_id` a finished hold already
    /// accepted: a prompt id names one turn, so a delayed or re-sent `Admit`
    /// is refused rather than rebound to a later hold (HORO-2250).
    KeyConflict,
    /// The period's pool exists in a unit other than USD cents.
    PoolUnitMismatch,
    /// `enforcement = "gateway"`: the gateway meters this spend per request
    /// and the hooks book nothing, so a charge path (`SubagentStop`,
    /// `SessionEnd`, the `Stop` sweep, `ChargeAgent`) was not written.
    /// Informational for a hook; never a reason to block anything.
    GatewayMetered,
    /// `SettleTail` for a session with no settled hold and no watermark
    /// under this budget: there is nothing to continue from, and charging
    /// the whole transcript history would be wrong.
    NoSettledLane,
    /// The charge's `event_time` falls in a closed period older than the
    /// oldest retained pool. Such a period was pruned (or never existed);
    /// its idempotency memory is gone, so a charge booked there could not be
    /// told from a replay of one already booked. Nothing is charged.
    EventBeforeRetention,
}

/// State reported by `Check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedBudgetCheckState {
    /// The lane holds an unexpired admission for the current period.
    Admitted,
    /// No lane hold, but budget remains.
    Available,
    /// No lane hold and less than a turn hold remains, so a new `Admit`
    /// would be denied.
    Exhausted,
}

/// Which soft limit a warning is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoftLimitScope {
    PerSession,
    PerAgent,
}

/// A warn-only soft-limit notice. Never changes an admission decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftLimitWarning {
    pub scope: SoftLimitScope,
    pub session_id: String,
    pub agent_id: Option<String>,
    pub used_plus_reserved_usd_cents: u64,
    pub threshold_usd_cents: u64,
}

/// Whether the shared-budget file in force is present and usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedBudgetConfigState {
    Absent,
    Valid,
    Invalid,
}

/// How the file on disk compares with the configuration the daemon runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedBudgetConfigDrift {
    None,
    Changed,
    Appeared,
    Removed,
    Unreadable,
}

/// The running configuration, as validated at daemon start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedBudgetConfigView {
    pub monthly_cap_usd_cents: u64,
    pub time_zone: String,
    pub turn_hold_usd_cents: u64,
    pub soft_limit_per_session_usd_cents: Option<u64>,
    pub soft_limit_per_agent_usd_cents: Option<u64>,
    pub subagent_unmeasured_charge_usd_cents: Option<u64>,
    /// How many models the file's `pricing_overrides` price (HORO-2196).
    #[serde(default)]
    pub pricing_override_count: u64,
}

/// The current budget period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedBudgetPeriod {
    pub pool_id: String,
    pub start: String,
    pub end: String,
}

/// One executor's spend in the current period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedBudgetExecutorRow {
    pub session_id: String,
    pub agent_id: Option<String>,
    pub executor_kind: ExecutorKind,
    pub used_usd_cents: u64,
    pub reserved_usd_cents: u64,
}

/// The authority's last balance answer as the daemon holds it. Text is
/// sanitised and bounded by the daemon (contract section 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseBalanceView {
    pub window_id: String,
    pub limit: i64,
    pub spent_settled: i64,
    pub held_active: i64,
    pub spent_other: i64,
    pub remaining: i64,
    pub version: i64,
    pub as_of: String,
    /// Whole seconds since the daemon received this answer.
    pub age_secs: u64,
}

/// Expired holds the authority still counts at the hold amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseOrphanView {
    pub count: u64,
    pub oldest_age_secs: Option<i64>,
    pub amount: u64,
}

/// The enterprise authority state (ADR-0027). Present on a [`SharedBudgetStatus`]
/// only when the file carries an `enterprise` block; ledger and memory only,
/// it never reflects a connector call made for the status read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseStatus {
    pub guarantee: String,
    pub registration_id: String,
    /// `ready`; `unusable` with the cause code in `connector_detail`; or
    /// `busy` when an admission or reconcile held the runtime and this status
    /// read did not wait (nothing below was read on that call).
    pub connector_state: String,
    pub connector_detail: Option<String>,
    pub installation_id: Option<String>,
    pub breaker_open: bool,
    pub consecutive_failures: u32,
    /// `fresh`, `stale` (older than `max_staleness_secs`) or `unavailable`
    /// (no balance cached since the daemon started, or, when
    /// `connector_state` is `busy`, not read on this call).
    pub freshness: String,
    pub max_staleness_secs: Option<u64>,
    pub balance: Option<EnterpriseBalanceView>,
    pub unresolved_reserves: u64,
    pub mirror_backlog: u64,
    pub mirror_backlog_oldest_age_secs: Option<u64>,
    /// Backlog items with no journalled op yet; their age is not recorded, so
    /// `mirror_backlog_oldest_age_secs` covers only the other items.
    #[serde(default)]
    pub mirror_backlog_unjournalled: u64,
    pub rejected_ops: u64,
    /// Rejected ops by their stored error-code class (`conflict`,
    /// `request_fenced`, ...); never connector text. Rejections made locally
    /// before the authority was asked carry their own classes
    /// (`circuit_open`, `registration_invalid`, `approval_drift`,
    /// `request_invalid`), so `conflict` is always an authority answer.
    #[serde(default)]
    pub rejected_by_code: BTreeMap<String, u64>,
    /// In-doubt reserves by the code of their last failed attempt.
    #[serde(default)]
    pub in_doubt_by_code: BTreeMap<String, u64>,
    /// Settle, charge or release ops the authority answered `conflict` to
    /// (contract section 5): journalled `rejected`, never retried.
    #[serde(default)]
    pub unsynced_conflict: u64,
    /// Live acked holds whose local lease has elapsed (contract section 6).
    /// A daemon restart counts every lease as elapsed, so this is Libra's
    /// conservative view, not the authority's.
    #[serde(default)]
    pub lease_lapsed_holds: u64,
    pub orphan_expiries: EnterpriseOrphanView,
}

/// The `Status` report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedBudgetStatus {
    pub basis: String,
    pub guarantee: String,
    pub scope: String,
    pub config_state: SharedBudgetConfigState,
    pub config_invalid_reason: Option<String>,
    /// Drift of the file on disk against what the daemon read at start.
    /// Informational: the daemon re-reads the file on every request, so
    /// `config_state` and `config` already describe the file in force.
    pub config_drift: SharedBudgetConfigDrift,
    /// The file in force differs from what was read at daemon start
    /// (created, edited, broken or deleted since).
    pub config_changed_since_start: bool,
    pub config_path: Option<String>,
    pub config_permissions_note: Option<String>,
    pub config: Option<SharedBudgetConfigView>,
    /// A pool of a later period than the clock's current one exists;
    /// admission denies until that is resolved.
    pub clock_anomaly: bool,
    /// Alias (`monthly-YYYY-MM`) of the newest pool when it is of a later
    /// period than the clock's, which is what causes `clock_anomaly`.
    pub future_pool_detected: Option<String>,
    pub period: Option<SharedBudgetPeriod>,
    /// Whether the current period's pool has been created yet (it is
    /// created lazily by the first `Admit`).
    pub pool_exists: bool,
    /// False when there is no usable configuration, so no capacity is
    /// known and none of the figures below are authoritative.
    pub capacity_known: bool,
    pub used_usd_cents: u64,
    pub reserved_usd_cents: u64,
    /// `cap - used - reserved`; negative on overrun. `None` without a
    /// usable configuration.
    pub remaining_usd_cents: Option<i64>,
    /// Sums to `used_usd_cents` / `reserved_usd_cents`, unattributed
    /// included.
    pub executors: Vec<SharedBudgetExecutorRow>,
    pub warnings: Vec<SoftLimitWarning>,
    /// Settlement telemetry (HORO-2196). Held in daemon memory: it counts
    /// since the daemon started and restarts at zero. The ledger rows
    /// (`usage_known`) are the durable record.
    ///
    /// Models seen in a transcript that the pricing table (plus the file's
    /// `pricing_overrides`) could not price, bounded and sanitised. A
    /// window containing one settled at the hold amount.
    #[serde(default)]
    pub unpriced_models: Vec<String>,
    /// Transcripts refused because their per-line session field named a
    /// different session than the hook's.
    #[serde(default)]
    pub transcript_binding_mismatches: u64,
    /// Windows or subagent files whose session could not be verified
    /// (field absent or unreadable); settled/charged conservatively.
    #[serde(default)]
    pub transcript_unverified: u64,
    /// Turn windows settled at the hold amount with `usage_known=false`
    /// because they could not be measured.
    #[serde(default)]
    pub unmeasured_settlements: u64,
    /// Subagent fallback charges written because the transcript could not
    /// be measured.
    #[serde(default)]
    pub unmeasured_charges: u64,
    /// Counted transcript records that carried no `message.id` and so
    /// could not be de-duplicated.
    #[serde(default)]
    pub id_less_records: u64,
    /// Transcript lines of another session (or another agent's file) that
    /// were ignored rather than charged.
    #[serde(default)]
    pub foreign_lines: u64,
    /// Subagent files a `Stop` sweep deferred to the next `Stop` because the
    /// per-sweep byte budget was spent.
    #[serde(default)]
    pub sweep_deferred_files: u64,
    /// Settlements, subagent charges or tail settlements whose transcript
    /// held a record stamped beyond now + skew (HORO-2217). Such a record is
    /// never trusted as a watermark.
    #[serde(default)]
    pub future_timestamp_settlements: u64,
    /// Who books spend: `"hooks"` (the default) or `"gateway"` (S11). The
    /// `guarantee` above is the matching label for this mode.
    #[serde(default = "default_enforcement")]
    pub enforcement: String,
    /// Gateway holds active right now in the current period's pool: requests
    /// reserved and not yet settled. Zero in `hooks` mode.
    #[serde(default)]
    pub gateway_in_flight: u64,
    /// Gateway settlements booked at the full reservation because the stream
    /// was cut short (the running gateway's counter; zero when none runs).
    #[serde(default)]
    pub truncated_settles: u64,
    /// Gateway requests whose actual input exceeded the modelled bound (the
    /// running gateway's counter; zero when none runs).
    #[serde(default)]
    pub input_bound_violations: u64,
    /// Distinct sessions that stopped in `gateway` mode without a single
    /// gateway row in the current pool: their spend bypassed the gateway and
    /// is NOT counted. Detection only. Daemon memory, since start.
    #[serde(default)]
    pub unrouted_sessions: u64,
    /// Gateway holds a previous process left active that the startup sweep
    /// booked at their reservation. Daemon memory, since start.
    #[serde(default)]
    pub orphans_booked: u64,
    /// Absent (and omitted from the wire) without an `enterprise` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enterprise: Option<EnterpriseStatus>,
}

fn default_enforcement() -> String {
    SHARED_BUDGET_ENFORCEMENT_HOOKS.to_string()
}

/// The response to a [`SharedBudgetRequest`] (embedded in
/// [`crate::Response::SharedBudget`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SharedBudgetOutcome {
    /// No shared-budget file: the budget is not in force and nothing was
    /// consulted or written.
    NotConfigured,
    Allowed {
        reservation_id: SharedPoolReservationId,
        pool_id: String,
        hold_usd_cents: u64,
        /// True when an existing unexpired lane hold was renewed instead
        /// of reserving again.
        hold_reused: bool,
        executor_kind: ExecutorKind,
        remaining_usd_cents: i64,
        period_end: String,
        warnings: Vec<SoftLimitWarning>,
        /// The hold was granted but the soft-limit warnings could not be
        /// computed; `warnings` is empty and says nothing about limits.
        warnings_unavailable: bool,
    },
    /// `enforcement = "gateway"`: the prompt may proceed and NO hold was
    /// reserved (there is no `reservation_id`); the gateway reserves each
    /// request. `remaining_usd_cents` is the pool's remaining budget.
    GatewayMetered {
        remaining_usd_cents: i64,
        period_end: String,
    },
    Denied {
        reason: SharedBudgetDenyReason,
        remaining_usd_cents: Option<i64>,
        period_end: Option<String>,
        detail: Option<String>,
    },
    Refused {
        reason: SharedBudgetRefusal,
    },
    Checked {
        state: SharedBudgetCheckState,
        remaining_usd_cents: i64,
        period_end: String,
    },
    Charged {
        reservation_id: SharedPoolReservationId,
        pool_id: String,
        amount_usd_cents: u64,
        /// True for an identical replay; nothing was written.
        already_charged: bool,
        executor_kind: ExecutorKind,
        remaining_usd_cents: i64,
        overrun_usd_cents: u64,
        capacity_known: bool,
        /// The event time named a later period than now, so the spend was
        /// booked to the current period instead of being dropped.
        event_time_clamped: bool,
    },
    /// Answer to [`SharedBudgetRequest::ChargeAgentTranscript`].
    TranscriptCharged {
        /// The row written; `None` when nothing new was booked.
        reservation_id: Option<SharedPoolReservationId>,
        pool_id: Option<String>,
        /// What this request added (the delta, or the fallback amount).
        amount_charged_usd_cents: u64,
        /// Everything now charged for this `(session, agent)` subagent
        /// transcript, including earlier calls and fallbacks.
        cumulative_usd_cents: u64,
        /// Nothing was written because the amount was already booked.
        already_charged: bool,
        executor_kind: ExecutorKind,
        remaining_usd_cents: i64,
        overrun_usd_cents: u64,
        /// False when the charge is the unmeasured fallback.
        usage_known: bool,
        unmeasured: bool,
        /// A model in the transcript could not be priced.
        unpriced: bool,
        /// The transcript's session could not be verified.
        transcript_unverified: bool,
        /// The transcript's per-line session field named a different
        /// session than the request. Its spend was not imported; the
        /// unmeasured fallback was charged instead.
        #[serde(default)]
        binding_mismatch: bool,
        event_time_clamped: bool,
    },
    /// Answer to [`SharedBudgetRequest::SettleTail`].
    TailSettled {
        /// The row written; `None` when nothing was charged.
        reservation_id: Option<SharedPoolReservationId>,
        pool_id: Option<String>,
        amount_charged_usd_cents: u64,
        /// An identical earlier tail charge was found (a retry).
        already_charged: bool,
        remaining_usd_cents: i64,
        overrun_usd_cents: u64,
        /// Records past the watermark exist but could not be measured
        /// (unreadable, over the cap, malformed, unpriced, unverifiable);
        /// nothing was charged for them.
        unmeasured: bool,
        unpriced: bool,
        transcript_unverified: bool,
        /// The transcript named another session; nothing was imported.
        binding_mismatch: bool,
    },
    /// Answer to [`SharedBudgetRequest::TranscriptReady`].
    TranscriptReadiness {
        /// `false` only when waiting could help: the file is not readable
        /// yet or holds no usage after the lane's window. `true` for
        /// everything else, including every genuine problem (a mismatch,
        /// malformed or unpriced usage, a scan cap), because a later probe
        /// would not change what `Finalize` books.
        ready: bool,
    },
    /// Answer to `SettleTurn` when Codex is enrolled. `disposition` is the
    /// daemon's short, content-free label for what happened (settled, already
    /// settled, charged after the fact, not applicable). It is for logs only:
    /// a client must not parse it.
    CodexTurnSettled {
        disposition: String,
    },
    Status(Box<SharedBudgetStatus>),
    /// Answer to `Reconcile` under an `enterprise` block.
    Reconciled(Box<EnterpriseReconcileReport>),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_the_snake_case_op_tag_and_reject_unknown_fields() {
        let admit = SharedBudgetRequest::Admit {
            session_id: "s".into(),
            agent_id: None,
            prompt_id: Some("p".into()),
            provider: None,
        };
        let json = serde_json::to_value(&admit).unwrap();
        assert_eq!(json["op"], "admit");
        let back: SharedBudgetRequest = serde_json::from_value(json).unwrap();
        assert_eq!(back, admit);

        assert!(serde_json::from_str::<SharedBudgetRequest>(
            r#"{"op":"admit","session_id":"s","bogus":1}"#
        )
        .is_err());
        // Optional fields may be omitted entirely.
        let minimal: SharedBudgetRequest =
            serde_json::from_str(r#"{"op":"check","session_id":"s"}"#).unwrap();
        assert_eq!(
            minimal,
            SharedBudgetRequest::Check {
                session_id: "s".into(),
                agent_id: None,
                provider: None,
            }
        );
        let status: SharedBudgetRequest = serde_json::from_str(r#"{"op":"status"}"#).unwrap();
        assert_eq!(status, SharedBudgetRequest::Status {});
    }

    #[test]
    fn reconcile_round_trips_with_its_report() {
        let request: SharedBudgetRequest = serde_json::from_str(r#"{"op":"reconcile"}"#).unwrap();
        assert_eq!(
            request,
            SharedBudgetRequest::Reconcile {
                max_calls: None,
                wall_ms: None
            }
        );
        let limited = SharedBudgetRequest::Reconcile {
            max_calls: Some(2),
            wall_ms: Some(3_000),
        };
        let json = serde_json::to_value(&limited).unwrap();
        assert_eq!(json["max_calls"], 2);
        assert_eq!(
            serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
            limited
        );
        let out = SharedBudgetOutcome::Reconciled(Box::new(EnterpriseReconcileReport {
            calls: 2,
            paused: Some("circuit_open".into()),
            ..EnterpriseReconcileReport::default()
        }));
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(json["outcome"], "reconciled");
        let back: SharedBudgetOutcome = serde_json::from_value(json).unwrap();
        assert_eq!(back, out);
    }

    #[test]
    fn charge_request_carries_a_typed_charge_source() {
        let json = r#"{"op":"charge_agent","session_id":"s","agent_id":"a","amount_usd_cents":7,
            "idempotency_key":"k","charge_source":"subagent_transcript"}"#;
        let req: SharedBudgetRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(
            req,
            SharedBudgetRequest::ChargeAgent {
                charge_source: ChargeSource::SubagentTranscript,
                event_time: None,
                ..
            }
        ));
        assert!(serde_json::from_str::<SharedBudgetRequest>(
            &json.replace("subagent_transcript", "made_up")
        )
        .is_err());
    }

    #[test]
    fn outcomes_round_trip() {
        let denied = SharedBudgetOutcome::Denied {
            reason: SharedBudgetDenyReason::CapExhausted,
            remaining_usd_cents: Some(-3),
            period_end: Some("2027-02-01T00:00:00Z".into()),
            detail: None,
        };
        let json = serde_json::to_value(&denied).unwrap();
        assert_eq!(json["outcome"], "denied");
        assert_eq!(json["reason"], "cap_exhausted");
        assert_eq!(
            serde_json::from_value::<SharedBudgetOutcome>(json).unwrap(),
            denied
        );
        let not_configured = serde_json::to_value(SharedBudgetOutcome::NotConfigured).unwrap();
        assert_eq!(not_configured["outcome"], "not_configured");
    }
    #[test]
    fn transcript_charge_request_round_trips_and_rejects_unknown_fields() {
        let req = SharedBudgetRequest::ChargeAgentTranscript {
            session_id: "s".into(),
            agent_id: Some("a".into()),
            agent_transcript_path: "/x/agent-a.jsonl".into(),
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["op"], "charge_agent_transcript");
        assert_eq!(
            serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
            req
        );
        // The caller supplies a path, never an amount.
        assert!(serde_json::from_str::<SharedBudgetRequest>(
            r#"{"op":"charge_agent_transcript","session_id":"s","agent_transcript_path":"/p",
            "amount_usd_cents":5}"#
        )
        .is_err());
        let minimal: SharedBudgetRequest = serde_json::from_str(
            r#"{"op":"charge_agent_transcript","session_id":"s","agent_transcript_path":"/p"}"#,
        )
        .unwrap();
        assert!(matches!(
            minimal,
            SharedBudgetRequest::ChargeAgentTranscript { agent_id: None, .. }
        ));
    }

    #[test]
    fn transcript_outcome_round_trips() {
        let charged = SharedBudgetOutcome::TranscriptCharged {
            reservation_id: None,
            pool_id: None,
            amount_charged_usd_cents: 0,
            cumulative_usd_cents: 750,
            already_charged: true,
            executor_kind: ExecutorKind::Agent,
            remaining_usd_cents: 99_250,
            overrun_usd_cents: 0,
            usage_known: true,
            unmeasured: false,
            unpriced: false,
            transcript_unverified: false,
            binding_mismatch: true,
            event_time_clamped: false,
        };
        let json = serde_json::to_value(&charged).unwrap();
        assert_eq!(json["outcome"], "transcript_charged");
        assert_eq!(
            serde_json::from_value::<SharedBudgetOutcome>(json).unwrap(),
            charged
        );
    }

    #[test]
    fn a_status_from_an_older_daemon_decodes_with_zeroed_settlement_telemetry() {
        let mut status = serde_json::to_value(SharedBudgetStatus {
            basis: SHARED_BUDGET_BASIS.into(),
            guarantee: SHARED_BUDGET_GUARANTEE.into(),
            scope: SHARED_BUDGET_SCOPE.into(),
            config_state: SharedBudgetConfigState::Absent,
            config_invalid_reason: None,
            config_drift: SharedBudgetConfigDrift::None,
            config_changed_since_start: false,
            config_path: None,
            config_permissions_note: None,
            config: None,
            clock_anomaly: false,
            future_pool_detected: None,
            period: None,
            pool_exists: false,
            capacity_known: false,
            used_usd_cents: 0,
            reserved_usd_cents: 0,
            remaining_usd_cents: None,
            executors: vec![],
            warnings: vec![],
            unpriced_models: vec!["m".into()],
            transcript_binding_mismatches: 3,
            transcript_unverified: 2,
            unmeasured_settlements: 4,
            unmeasured_charges: 5,
            id_less_records: 6,
            foreign_lines: 7,
            sweep_deferred_files: 8,
            future_timestamp_settlements: 9,
            enforcement: SHARED_BUDGET_ENFORCEMENT_HOOKS.into(),
            gateway_in_flight: 0,
            truncated_settles: 0,
            input_bound_violations: 0,
            unrouted_sessions: 0,
            orphans_booked: 0,
            enterprise: None,
        })
        .unwrap();
        let obj = status.as_object_mut().unwrap();
        for k in [
            "unpriced_models",
            "transcript_binding_mismatches",
            "transcript_unverified",
            "unmeasured_settlements",
            "unmeasured_charges",
            "id_less_records",
            "foreign_lines",
            "sweep_deferred_files",
            "future_timestamp_settlements",
            "enforcement",
            "gateway_in_flight",
            "truncated_settles",
            "input_bound_violations",
            "unrouted_sessions",
            "orphans_booked",
        ] {
            obj.remove(k);
        }
        let back: SharedBudgetStatus = serde_json::from_value(status).unwrap();
        assert_eq!(back.enforcement, SHARED_BUDGET_ENFORCEMENT_HOOKS);
        assert_eq!(
            (
                back.gateway_in_flight,
                back.truncated_settles,
                back.input_bound_violations,
                back.unrouted_sessions,
                back.orphans_booked
            ),
            (0, 0, 0, 0, 0)
        );
        assert!(back.unpriced_models.is_empty());
        assert_eq!(
            (
                back.transcript_binding_mismatches,
                back.transcript_unverified,
                back.unmeasured_settlements,
                back.unmeasured_charges
            ),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn settle_tail_request_and_outcome_round_trip() {
        let req = SharedBudgetRequest::SettleTail {
            session_id: "s".into(),
            transcript_path: "/x/s.jsonl".into(),
            provider: None,
        };
        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["op"], "settle_tail");
        assert_eq!(
            serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
            req
        );
        assert!(serde_json::from_str::<SharedBudgetRequest>(
            r#"{"op":"settle_tail","session_id":"s","transcript_path":"/p","amount":1}"#
        )
        .is_err());
        assert!(serde_json::from_str::<SharedBudgetRequest>(
            r#"{"op":"settle_tail","session_id":"s"}"#
        )
        .is_err());

        let out = SharedBudgetOutcome::TailSettled {
            reservation_id: None,
            pool_id: Some("metered:local-budget/monthly-2027-01".into()),
            amount_charged_usd_cents: 600,
            already_charged: false,
            remaining_usd_cents: 99_000,
            overrun_usd_cents: 0,
            unmeasured: false,
            unpriced: true,
            transcript_unverified: false,
            binding_mismatch: true,
        };
        let json = serde_json::to_value(&out).unwrap();
        assert_eq!(json["outcome"], "tail_settled");
        assert_eq!(
            serde_json::from_value::<SharedBudgetOutcome>(json).unwrap(),
            out
        );
        let refused = SharedBudgetOutcome::Refused {
            reason: SharedBudgetRefusal::NoSettledLane,
        };
        assert_eq!(
            serde_json::to_value(&refused).unwrap()["reason"],
            "no_settled_lane"
        );
    }

    /// Claude-visible wire bytes are frozen (HORO-2281, C1): adding a
    /// provider to the protocol must not change what a Claude Admit or
    /// Check serializes to.
    #[test]
    fn claude_admit_and_check_serialize_to_the_v24_bytes() {
        let admit = SharedBudgetRequest::Admit {
            session_id: "s".into(),
            agent_id: None,
            prompt_id: Some("p".into()),
            provider: None,
        };
        assert_eq!(
            serde_json::to_string(&admit).unwrap(),
            r#"{"op":"admit","session_id":"s","agent_id":null,"prompt_id":"p"}"#
        );
        let check = SharedBudgetRequest::Check {
            session_id: "s".into(),
            agent_id: Some("a".into()),
            provider: None,
        };
        assert_eq!(
            serde_json::to_string(&check).unwrap(),
            r#"{"op":"check","session_id":"s","agent_id":"a"}"#
        );
    }

    /// HORO-2282 (C2 prerequisites): the lane-taking request kinds gain the
    /// same optional `provider`; a Claude request must stay byte-exact.
    #[test]
    fn claude_charge_settle_tail_and_transcript_ready_serialize_to_the_v24_bytes() {
        let charge = SharedBudgetRequest::ChargeAgent {
            session_id: "s".into(),
            agent_id: Some("a".into()),
            amount_usd_cents: 7,
            idempotency_key: "k".into(),
            charge_source: ChargeSource::SubagentTranscript,
            event_time: None,
            provider: None,
        };
        assert_eq!(
            serde_json::to_string(&charge).unwrap(),
            r#"{"op":"charge_agent","session_id":"s","agent_id":"a","amount_usd_cents":7,"idempotency_key":"k","charge_source":"subagent_transcript","event_time":null}"#
        );
        let tail = SharedBudgetRequest::SettleTail {
            session_id: "s".into(),
            transcript_path: "/x/s.jsonl".into(),
            provider: None,
        };
        assert_eq!(
            serde_json::to_string(&tail).unwrap(),
            r#"{"op":"settle_tail","session_id":"s","transcript_path":"/x/s.jsonl"}"#
        );
        let ready = SharedBudgetRequest::TranscriptReady {
            session_id: "s".into(),
            transcript_path: "/x/s.jsonl".into(),
            provider: None,
        };
        assert_eq!(
            serde_json::to_string(&ready).unwrap(),
            r#"{"op":"transcript_ready","session_id":"s","transcript_path":"/x/s.jsonl"}"#
        );
    }

    #[test]
    fn a_v24_lane_request_without_provider_deserializes_to_none() {
        let tail: SharedBudgetRequest =
            serde_json::from_str(r#"{"op":"settle_tail","session_id":"s","transcript_path":"/p"}"#)
                .unwrap();
        assert_eq!(
            tail,
            SharedBudgetRequest::SettleTail {
                session_id: "s".into(),
                transcript_path: "/p".into(),
                provider: None,
            }
        );
    }

    #[test]
    fn a_codex_provider_on_the_lane_requests_serializes_and_round_trips() {
        for req in [
            SharedBudgetRequest::ChargeAgent {
                session_id: "s".into(),
                agent_id: None,
                amount_usd_cents: 1,
                idempotency_key: "k".into(),
                charge_source: ChargeSource::TurnHold,
                event_time: None,
                provider: Some("codex".into()),
            },
            SharedBudgetRequest::SettleTail {
                session_id: "s".into(),
                transcript_path: "/p".into(),
                provider: Some("codex".into()),
            },
            SharedBudgetRequest::TranscriptReady {
                session_id: "s".into(),
                transcript_path: "/p".into(),
                provider: Some("codex".into()),
            },
        ] {
            let json = serde_json::to_value(&req).unwrap();
            assert_eq!(json["provider"], "codex");
            assert_eq!(
                serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
                req
            );
        }
    }

    #[test]
    fn a_v24_request_without_provider_deserializes_to_none() {
        let admit: SharedBudgetRequest = serde_json::from_str(
            r#"{"op":"admit","session_id":"s","agent_id":null,"prompt_id":"p"}"#,
        )
        .unwrap();
        assert_eq!(
            admit,
            SharedBudgetRequest::Admit {
                session_id: "s".into(),
                agent_id: None,
                prompt_id: Some("p".into()),
                provider: None,
            }
        );
    }

    #[test]
    fn a_codex_provider_is_serialized_and_round_trips() {
        let check = SharedBudgetRequest::Check {
            session_id: "s".into(),
            agent_id: None,
            provider: Some("codex".into()),
        };
        let json = serde_json::to_value(&check).unwrap();
        assert_eq!(json["provider"], "codex");
        assert_eq!(
            serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
            check
        );
    }

    #[test]
    fn unsupported_provider_uses_the_snake_case_wire_name() {
        assert_eq!(
            serde_json::to_value(SharedBudgetRefusal::UnsupportedProvider).unwrap(),
            "unsupported_provider"
        );
    }

    #[test]
    fn settle_turn_omits_absent_optionals_and_rejects_unknown_fields() {
        let bare = SharedBudgetRequest::SettleTurn {
            session_id: "s".into(),
            turn_id: "t".into(),
            model: None,
            transcript_path: None,
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"op":"settle_turn","session_id":"s","turn_id":"t"})
        );
        assert_eq!(
            serde_json::from_value::<SharedBudgetRequest>(json).unwrap(),
            bare
        );
        assert!(serde_json::from_str::<SharedBudgetRequest>(
            r#"{"op":"settle_turn","session_id":"s","turn_id":"t","provider":"codex"}"#
        )
        .is_err());
    }

    #[test]
    fn codex_turn_settled_outcome_round_trips() {
        let o = SharedBudgetOutcome::CodexTurnSettled {
            disposition: "settled".into(),
        };
        let back: SharedBudgetOutcome =
            serde_json::from_value(serde_json::to_value(&o).unwrap()).unwrap();
        assert_eq!(back, o);
    }

    #[test]
    fn the_gateway_outcome_has_no_reservation_and_a_distinct_wire_tag() {
        let outcome = SharedBudgetOutcome::GatewayMetered {
            remaining_usd_cents: 4_200,
            period_end: "2027-02-01T00:00:00Z".into(),
        };
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["outcome"], "gateway_metered");
        assert!(json.get("reservation_id").is_none());
        assert_eq!(
            serde_json::from_value::<SharedBudgetOutcome>(json).unwrap(),
            outcome
        );
        let refused = serde_json::to_value(SharedBudgetOutcome::Refused {
            reason: SharedBudgetRefusal::GatewayMetered,
        })
        .unwrap();
        assert_eq!(refused["reason"], "gateway_metered");
    }

    #[test]
    fn the_gateway_guarantee_label_is_separate_and_the_hooks_label_is_unchanged() {
        assert_eq!(
            SHARED_BUDGET_GUARANTEE_GATEWAY,
            "gateway-reserved-modelled-worst-case"
        );
        assert_eq!(SHARED_BUDGET_GUARANTEE, "admission-bounded-cooperative");
        assert_eq!(crate::PROTOCOL_VERSION, 25);
    }

    #[test]
    fn sync_guarantee_passes_known_labels_through_and_never_upgrades() {
        use libra_governor_domain::sync_record::SyncGuarantee as G;
        assert_eq!(
            sync_guarantee_for_label(SHARED_BUDGET_GUARANTEE),
            G::AdmissionBoundedCooperative
        );
        assert_eq!(
            sync_guarantee_for_label(SHARED_BUDGET_GUARANTEE_GATEWAY),
            G::GatewayReservedModelledWorstCase
        );
        assert_eq!(
            sync_guarantee_for_label(SHARED_BUDGET_GUARANTEE_ENTERPRISE),
            G::AdmissionBoundedCooperativeAuthorityReserved
        );
        for other in [
            "",
            "hard-cap",
            "none",
            "Admission-Bounded-Cooperative",
            "gateway-reserved",
        ] {
            assert_eq!(sync_guarantee_for_label(other), G::Unknown, "{other:?}");
        }
    }
}
