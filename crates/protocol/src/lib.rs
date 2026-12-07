//! `libra-governor-protocol` — the versioned request/response protocol
//! spoken between a Libra client (the `libra-governor` CLI's `hook` and
//! `statusline` subcommands) and the local Governor daemon.
//!
//! # Transport
//!
//! JSON over a Unix domain socket, one request per connection: a client
//! connects, writes exactly one newline-delimited JSON [`RequestEnvelope`],
//! reads exactly one newline-delimited JSON [`ResponseEnvelope`], and
//! closes. See [`wire`] for the framing helpers both the daemon and the
//! CLI client use.
//!
//! # Versioning
//!
//! Every envelope carries a required `protocol_version` field (see
//! [`PROTOCOL_VERSION`]). It is not defaulted and not optional: a client
//! or daemon on a different protocol version must fail loudly (a
//! [`Response::Error`]) rather than silently misinterpret a message shape
//! it does not actually understand.

pub mod execution_owner;
pub mod host_event;
pub mod launch;
pub mod metered_pool;
pub mod shared_budget;
pub use execution_owner::{
    ExecutionEffect, ExecutionOperation, ExecutionOwnerOutcome, ExecutionOwnerRequest,
    NativeExecutionContext,
};
pub use launch::{
    LaunchOutcome, LaunchRequest, PoolStatus, UnavailableReason, WaitReason,
    LAUNCH_GATE_ENFORCEMENT_SCOPE,
};
pub use metered_pool::{
    MeteredPoolOutcome, MeteredPoolRequest, MeteredPoolSessionUsage, MeteredPoolSnapshotStatus,
    MeteredPoolStatus, MeteredRefusal, METERED_POOL_ENFORCEMENT_SCOPE,
};
pub use shared_budget::{
    sync_guarantee_for_label, EnterpriseBalanceView, EnterpriseOrphanView,
    EnterpriseReconcileReport, EnterpriseStatus, SharedBudgetCheckState, SharedBudgetConfigDrift,
    SharedBudgetConfigState, SharedBudgetConfigView, SharedBudgetDenyReason,
    SharedBudgetExecutorRow, SharedBudgetOutcome, SharedBudgetPeriod, SharedBudgetRefusal,
    SharedBudgetRequest, SharedBudgetStatus, SoftLimitScope, SoftLimitWarning, SHARED_BUDGET_BASIS,
    SHARED_BUDGET_ENFORCEMENT_GATEWAY, SHARED_BUDGET_ENFORCEMENT_HOOKS, SHARED_BUDGET_GUARANTEE,
    SHARED_BUDGET_GUARANTEE_ENTERPRISE, SHARED_BUDGET_GUARANTEE_GATEWAY, SHARED_BUDGET_SCOPE,
};
mod messages;
pub mod wire;

pub use host_event::{
    validate_host_event, validate_host_json, validate_host_snapshot, HostBindingFailure,
    HostBindingReason, HostBindingStage, HostCapabilitySnapshot, HostEventKind, HostEventScope,
    ValidatedHostCapabilitySnapshot, ValidatedHostEvent,
};
pub use libra_governor_domain::Estimate;
pub use libra_governor_domain::{
    BudgetSnapshot, BusinessContextSummary, Confidence, CredentialCustody, EnforcementCapabilities,
    EnforcementTier, ExecutionOutcome, Headroom, LedgerFreshness, LedgerFreshnessUnknown,
    MonetaryEnforcement, NoMonetaryCap, PlanId, PolicyDecision, ReservationState, ResourceAmount,
    ResourceKind, SharedPoolReservationId, TaskId, UsageAccounting,
};
pub use libra_governor_estimator::{
    AdmissionOutcome, AdmissionPolicy, AdmissionStats, CoverageReport, QuantileCoverage, Stratum,
};
pub use messages::{
    AdmissionPolicyReport, BudgetPosture, BudgetScope, CalibrationReportResult, ConfiguredBudget,
    DoctorResult, FinalizeOutcome, FinalizeResult, GatewayStatusResult, OutcomeRecordedOutcome,
    OutcomeRecordedResult, PreflightResult, ReconSummary, ReplanState, Request, RequestEnvelope,
    Response, ResponseEnvelope, SignedOutcomeClaimWire, StatusResult, StatusScope, TaskSummary,
};

/// The protocol version this build of the crate speaks. Bump on any
/// breaking change to [`Request`] or [`Response`] shapes.
///
/// Bumped 1 -> 2 for HORO-1126: `Request` gained `ToolInvoked`/`Finalize`
/// variants and `Response` gained `Finalize`/`Ack`, which a v1 peer cannot
/// decode. Known limitation: a long-lived v1 daemon left running across
/// this upgrade will reject every v2 client request as a version
/// mismatch — see the HORO-1126 PR description. The daemon must be
/// restarted (killed, then re-spawned on the next hook invocation) after
/// upgrading.
///
/// Bumped 2 -> 3 for HORO-1132: `Request` gained `CalibrationReport` and
/// `Response` gained the matching `CalibrationReport` variant. Same known
/// limitation as the 1 -> 2 bump: a long-lived v2 daemon must be
/// restarted after upgrading.
///
/// Bumped 3 -> 4 for HORO-1139: `PreflightResult` gained `plan_id` and
/// `TaskSummary` gained `plan_id`/`remaining_estimate`/`replan_state` —
/// a v3 client would silently fail to deserialize these new required
/// fields. Same known limitation as the earlier bumps: a long-lived v3
/// daemon must be restarted after upgrading.
///
/// Bumped 4 -> 5 for HORO-1141: `PreflightResult` gained
/// `admission`/`completion_reserve` and `ExecutionReceipt` (embedded in
/// `FinalizeResult` -> `Response::Finalize`) gained `reservations` — a
/// v4 client would silently fail to deserialize these new required
/// fields. Same known limitation as the earlier bumps: a long-lived v4
/// daemon must be restarted after upgrading.
///
/// Bumped 5 -> 6 for HORO-1144: `Request` gained `GatewayStatus` and
/// `Response` gained the matching `GatewayStatus` variant, which a v5
/// peer cannot decode. Same known limitation as the earlier bumps: a
/// long-lived v5 daemon must be restarted after upgrading.
///
/// Bumped 6 -> 7 for HORO-1150: `Request` gained `Doctor` and `Response`
/// gained the matching `Doctor` variant, which a v6 peer cannot decode.
/// Same known limitation as the earlier bumps: a long-lived v6 daemon
/// must be restarted after upgrading — `libra-governor doctor` itself
/// surfaces this plainly (a protocol-version-mismatch `Response::Error`
/// renders as a failed "daemon reachable" check rather than a crash).
///
/// Bumped 7 -> 8 for HORO-1174 (local extension points): three
/// independent breaking shape changes, following the same precedent as
/// every bump above. `Request` gained `RecordOutcome` and `Response`
/// gained the matching `OutcomeRecorded` variant, which a v7 peer cannot
/// decode; `PreflightResult` gained `business_context`; `DoctorResult`
/// gained five new fields
/// (`extension_business_context_configured`/`extension_policy_webhook_configured`/
/// `extension_events_configured`/`extension_events_pending`/
/// `extension_config_error`). Same known limitation as every earlier
/// bump: a long-lived v7 daemon must be restarted after upgrading.
///
/// Bumped 8 -> 9 for HORO-1634: `StatusResult` gained `task_budget`, a
/// required field a v8 client would silently fail to deserialize. The
/// field rides the existing `Status` round trip deliberately — the
/// statusline provider's whole probe is budgeted at 200 ms across two
/// round trips, and a budget figure that cost a third request would not
/// be worth a statusline. Same known limitation as every earlier bump: a
/// long-lived v8 daemon must be restarted after upgrading, which the
/// statusline provider reports as its own `daemon_protocol_mismatch`
/// no-reading rather than as "no task".
///
/// Bumped 9 -> 10 for HORO-1725: `Request::Finalize` gained
/// `transcript_path`, a required field a v9 peer cannot decode. It is
/// what lets a receipt record *measured* token usage instead of an empty
/// `actual_usage`, which in turn is what lets
/// `Estimate::resource_p80` ever be `Some` — before this, every task on
/// a live store reserved the identical policy-target constant. Same known
/// limitation as every earlier bump: a long-lived v9 daemon must be
/// restarted after upgrading.
///
/// Bumped 10 -> 11 for HORO-1709: [`messages::StatusResult`] gained
/// `task_budget_amounts` and `configured_budget`. They are what let a
/// rendering surface say how much of an envelope is left *in the unit the
/// envelope is denominated in* rather than only as a share of itself —
/// and, separately, let an idle daemon report the envelope that would
/// govern the next task without that being mistaken for an active task's
/// remaining capacity.
///
/// Unlike most bumps above, the shape change here would **not** fail a
/// decode on its own, and the doc should not claim otherwise: both new
/// fields are `Option`, and serde defaults a missing `Option` to `None`
/// rather than erroring. A v11 client handed a v10 `StatusResult` would
/// deserialize it happily — and then report "no amounts available" about
/// a daemon whose only defect is being old. That silent downgrade of
/// *stale* to *unknown* is precisely what this bump exists to prevent:
/// the envelope's version check rejects the exchange outright, and the
/// statusline provider renders a `daemon_protocol_mismatch` no-reading
/// that names the real problem.
///
/// (The same correction applies to the 8 -> 9 entry above, which
/// described `task_budget` — also an `Option` — as a field a v8 client
/// "would silently fail to deserialize". The bump was right; that
/// reasoning for it was not.)
///
/// Same known limitation as every earlier bump: a long-lived v10 daemon
/// must be restarted after upgrading.
///
/// Bumped 11 -> 12 for the identity-v1 owner request and typed association
/// results. Status now requires an explicit host-latest scope, and unknown
/// request dimensions fail decoding rather than silently narrowing identity.
/// A long-lived v11 daemon must be restarted before owner traffic.
///
/// Bumped 12 -> 13 for ADR-0017/HORO-1727's outcome-attestation trust
/// boundary and conflict-semantics correction: `OutcomeRecordedOutcome`
/// gained `NoSuchPlan`/`IdempotencyKeyReused`, and `OutcomeRecordedResult`
/// gained `authoritative`/`contract_revision` — a v12 peer's
/// `deny_unknown_fields`-enforced decoder cannot parse either. Same known
/// limitation as every earlier bump: a long-lived v12 daemon must be
/// restarted after upgrading.
///
/// Bumped 13 -> 14 for HORO-1727 PR 5b's verified-provider signature
/// plumbing: `Request::RecordOutcome` gained `signed_claim: Option<SignedOutcomeClaimWire>`
/// — a v13 peer's `deny_unknown_fields`-enforced decoder cannot parse it.
/// Still production-unreachable either way (ADR-0017): nothing populates
/// `DaemonConfig::outcome_authority` with `Some` outside test code, so
/// the new field is always `None` on a real push today. Same known
/// limitation as every earlier bump: a long-lived v13 daemon must be
/// restarted after upgrading.
///
/// Bumped 14 -> 15 for HORO-1863's Codex turn-scoped measured usage:
/// `libra_governor_domain::EXECUTION_ASSOCIATION_VERSION` moved 1 -> 2 in
/// the same change (the owner route now accepts `Stop.transcript_path`
/// for a Codex identity instead of unconditionally refusing it), and the
/// daemon only self-restarts on a *newer* protocol version offered by a
/// client (see HORO-1169). Without this bump, an already-running v14
/// daemon would silently return `Unsupported` for every Codex owner-route
/// operation after this ships, with no restart trigger, until an operator
/// restarts it by hand — the same failure mode HORO-1169 fixed once
/// already. This bump is precedent, not new association-version wire
/// data: `EXECUTION_ASSOCIATION_VERSION` is carried on
/// `ExecutionOwnerRequest` itself and is never persisted.
///
/// Bumped 15 -> 16 for HORO-1766's launch-gate admission primitive:
/// `Request` gained `Launch` and `Response` gained the matching `Launch`
/// variant, which a v15 peer's `deny_unknown_fields`-enforced decoder
/// cannot parse. Off by default either way (no `[launcher]` section in
/// `config.json` means every `Admit` answers `Unavailable { reason:
/// not_enabled }`) — but the shape itself is new wire data, so the bump
/// follows every earlier precedent: a long-lived v15 daemon must be
/// restarted after upgrading before launch-gate traffic is reachable.
///
/// Bumped 16 -> 17 for HORO-1904's task-budget ledger freshness report:
/// `StatusResult` gained `task_budget_freshness` and
/// `ExecutionOwnerOutcome::Resolved` gained `budget_freshness`, both
/// `Option<LedgerFreshness>`. Same precedent as the 10 -> 11 bump above
/// (HORO-1709): an `Option` field would not fail a v16 peer's decode on
/// its own, but silently defaulting to `None` would misreport a
/// genuinely stale ledger reading as merely absent — the version check
/// rejects that exchange instead of letting it happen quietly. A
/// long-lived v16 daemon must be restarted after upgrading.
///
/// Bumped 17 -> 18 for HORO-1915's metered shared-pool IPC: `Request`
/// gained `MeteredPool` and `Response` gained the matching `MeteredPool`
/// variant, which a v17 peer's `deny_unknown_fields`-enforced decoder
/// cannot parse. Structurally independent of HORO-1766's `Launch`
/// variant (same precedent as the 15 -> 16 bump): a metered pool is a
/// distinct, separately-namespaced pool kind, and this phase has no
/// production feed provisioning one (see `crate::metered_pool` module
/// docs) — but the shape itself is new wire data, so the bump follows
/// every earlier precedent: a long-lived v17 daemon must be restarted
/// after upgrading before metered-pool traffic is reachable.
///
/// v19 (HORO-1727 S5): the daemon discloses turn scope. `BudgetSnapshot`
/// gained an optional `turn_ceiling`, `BudgetPosture` gained `TurnScoped`,
/// `ConfiguredBudget.ceiling` became optional beside a new `turn_ceiling`,
/// and `DoctorResult` gained `lifetime_scope`. An optional field or a new
/// variant would be silently dropped or rejected by a v18 peer's
/// `deny_unknown_fields` decoder and would downgrade a turn-scoped task to
/// a misleading 150,000 lifetime budget, so the shape change is a bump: a
/// long-lived v18 daemon must be restarted after upgrading.
///
/// v20 (HORO-2195): the local monthly shared budget. `Request` gained
/// `SharedBudget` and `Response` gained the matching `SharedBudget`
/// variant, which a v19 peer's `deny_unknown_fields` decoder cannot
/// parse. Existing requests are unchanged; the generic `MeteredPool`
/// request now refuses the `local-budget` owner (a behaviour change on an
/// owner no earlier daemon could have provisioned). A long-lived v19
/// daemon must be restarted after upgrading before shared-budget traffic
/// is reachable.
///
/// v21 (HORO-2196): shared-budget settlement. `SharedBudgetRequest` gained
/// `ChargeAgentTranscript` (a subagent transcript, charged by cumulative
/// delta) and `SettleTail` (the main transcript's records after the last
/// `Stop`); `SharedBudgetOutcome` gained `TranscriptCharged` (with a
/// `binding_mismatch` flag) and `TailSettled`; `SharedBudgetRefusal` gained
/// `NoSettledLane`; and `SharedBudgetStatus` gained the settlement
/// telemetry fields (`unpriced_models`, `transcript_binding_mismatches`,
/// `transcript_unverified`, `unmeasured_settlements`, `unmeasured_charges`,
/// `id_less_records`, `foreign_lines`, `sweep_deferred_files`). A v20 peer's
/// decoder cannot parse the new variants, so a long-lived v20 daemon must
/// be restarted after upgrading.
///
/// v22 (HORO-2197): legacy-route executor attribution. `Preflight` and
/// `ToolInvoked` gained optional `agent_id` and `provider`, and `Finalize`
/// gained an optional `agent_id`, so a subagent's tool call (which carries
/// its parent's `session_id`) is booked to its own `(session, agent)` lane
/// instead of the parent's. The fields are omitted from the wire when
/// absent, so a v22 client's main-executor traffic is byte-identical to
/// v21. They are a bump rather than a silent addition because a v21
/// daemon's `deny_unknown_fields` decoder rejects them outright and, worse,
/// would otherwise keep mis-attributing: a long-lived v21 daemon must be
/// restarted after upgrading.
///
/// v23 (HORO-2246): `SharedBudgetRequest` gained `TranscriptReady` (a
/// read-only "is this turn's transcript flushed yet?" probe the `Stop` hook
/// polls before it sends `Finalize`) and `SharedBudgetOutcome` gained
/// `TranscriptReadiness`. A v22 peer's decoder cannot parse either, so a
/// long-lived v22 daemon must be restarted after upgrading; until then the
/// hook's probe fails and `Stop` proceeds without waiting.
///
/// v24 (HORO-2250): `Request::Finalize` gained an optional `prompt_id`, the
/// prompt whose turn the `Stop` ends, so a replayed `Stop` cannot settle the
/// next turn's shared-budget hold. A v23 daemon's `deny_unknown_fields`
/// decoder rejects a `Finalize` that carries it, so a long-lived v23 daemon
/// must be restarted after upgrading; the hook omits the field when the
/// payload has none.
/// `SharedBudgetRefusal` also gained `EventBeforeRetention` (a charge whose
/// event time precedes every retained pool), which a v23 decoder cannot parse.
///
/// v25 (HORO-2281): `SharedBudgetRequest::Admit` and `Check` gained an
/// optional `provider`, and `SharedBudgetRefusal` gained `UnsupportedProvider`,
/// so the shared budget can key a lane by `(provider, session)` instead of the
/// raw session id. The field is omitted from the wire when absent, so Claude
/// Code traffic is byte-identical to v24. A v24 daemon's `deny_unknown_fields`
/// decoder rejects an `Admit` or `Check` that carries it, so a long-lived v24
/// daemon must be restarted after upgrading; the hook's one-retry stale-daemon
/// path covers that. HORO-2282 adds the same optional, omitted-when-absent
/// `provider` to `ChargeAgent`, `SettleTail` and `TranscriptReady` without a
/// further bump: no shipped client sets it yet.
///
/// Still v25 (HORO-2274, S11f; v25 is unreleased, so no second bump):
/// `SharedBudgetOutcome` gained `GatewayMetered` (the answer to an `Admit`
/// under `enforcement = "gateway"`, with no `reservation_id`),
/// `SharedBudgetRefusal` gained `GatewayMetered` (a hook charge path that
/// booked nothing because the gateway meters spend), and
/// `SharedBudgetStatus` gained `enforcement`, `gateway_in_flight`,
/// `truncated_settles`, `input_bound_violations`, `unrouted_sessions` and
/// `orphans_booked`, all defaulted when absent. A v24 decoder cannot parse
/// the new outcome, and the envelope version check fails a v24 hook against
/// a v25 daemon (and the reverse) closed at prompt admission.
///
/// Still v25 (HORO-2570, P7): `SharedBudgetRequest` gained `Reconcile` and
/// `SharedBudgetOutcome` gained `Reconciled`, the enterprise reconciler
/// pass and its report. The additive variant is deliberate, with no bump: a
/// v25 daemon built before it answers `Reconcile` with `malformed request`
/// (fail closed, nothing is reconciled), and such a stale daemon runs
/// without the periodic tick until it is restarted.
pub const PROTOCOL_VERSION: u32 = 25;
