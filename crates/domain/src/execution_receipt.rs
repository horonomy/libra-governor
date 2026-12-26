//! [`ExecutionReceipt`] — the estimate-vs-actual record used for
//! calibration.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    execution_outcome::ExecutionOutcome, execution_plan::PlanId, regime::RegimeProvenance,
    resource_amount::ResourceAmount, task_features::TaskFeatures, task_identity::TaskId,
};

/// Reservation/release/overrun evidence recorded onto an
/// [`ExecutionReceipt`] at finalization (HORO-1141) — the receipt-level
/// half of the ticket's "Receipt records reservation/release/overrun
/// evidence" acceptance criterion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReservationEvidence {
    pub reserved_total: ResourceAmount,
    pub settled_total: ResourceAmount,
    pub released_total: ResourceAmount,
    /// `None` when no reservation overran. Never `Some(zero)`.
    pub overrun_total: Option<ResourceAmount>,
    pub completion_reserve_initial: ResourceAmount,
    pub completion_reserve_remaining: ResourceAmount,
    pub reservation_count: u32,
    /// How many settlements carried a real, reported usage figure rather
    /// than the conservative reserved-amount fallback (see
    /// [`crate::Reservation::usage_known`]).
    pub usage_known_count: u32,
}

/// The recorded actuals for one task's execution, tied back to the plan
/// (and therefore contract revision) it was estimated against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub task_id: TaskId,
    /// The contract revision in force when this receipt was recorded.
    pub contract_revision: u32,
    /// The plan/estimate this receipt is being compared against.
    pub plan_id: PlanId,
    /// Wall-clock duration actually spent, in seconds.
    pub actual_duration_secs: u64,
    /// Actual resource usage. A `Vec` because real execution may consume
    /// more than one kind of resource (e.g. both provider USD and a
    /// subscription quota percentage) and none should be discarded to
    /// force-fit a single field.
    pub actual_usage: Vec<ResourceAmount>,
    pub outcome: ExecutionOutcome,
    pub recorded_at: OffsetDateTime,
    /// Number of tool invocations observed in the finalized turn (see
    /// `PostToolUse` hook counter, HORO-1126; counted from zero at each
    /// fresh `Preflight`, HORO-3139). Receipts written before that change
    /// hold the session's running total. `0` is a genuine count, not a
    /// missing-data marker — the counter always starts at zero and is
    /// always available once a session exists.
    pub tool_call_count: u64,
    /// The model identifier reported by the harness's hook payload, if
    /// any. `None` when the harness does not expose it (see
    /// [`Self::provider`] docs — this is a real, honestly-`None`-able
    /// field, not a placeholder that will always be populated later).
    pub model: Option<String>,
    /// The provider identifier. Neither host's `Stop` hook payload
    /// exposes a provider field of its own (only `model`, and even that
    /// is absent on Claude Code's real `Stop` payload — see `model`
    /// docs above), so this is never parsed from harness payload data.
    /// Instead it is the calling CLI entry point's own known agent-kind
    /// label (`"claude-code"` / `"codex"`) — see `Request::Finalize`
    /// docs (HORO-1689) — which is always known with certainty
    /// regardless of what either harness's payload does or does not
    /// expose.
    pub provider: Option<String>,
    /// The preflight-knowable [`TaskFeatures`] this task's plan was
    /// estimated against, if any (HORO-1130). `None` for a pre-MVP-2
    /// receipt recorded before this field existed — a genuinely absent
    /// value, not a placeholder; such a receipt still contributes to
    /// global-tier estimation (see `libra-governor-estimator`), just
    /// never to a class-bucketed tier.
    pub task_features: Option<TaskFeatures>,
    /// Reservation/release/overrun evidence for this task's resource
    /// envelope (HORO-1141), if the daemon's reservation ledger was in
    /// use for this task. `None` for a pre-HORO-1141 receipt or a task
    /// with no `task_budgets` row — a genuinely absent value, not a
    /// placeholder.
    pub reservations: Option<ReservationEvidence>,
    /// The execution regime this task finalized under, computed once at
    /// finalize time from the task's own gateway requests plus whatever
    /// the harness reported (HORO-1671). `None` for a pre-HORO-1671
    /// receipt — never backfilled or guessed; still contributes to
    /// global-tier estimation (an honestly pre-regime record), just like
    /// a `None` `task_features`.
    pub regime: Option<RegimeProvenance>,
}

impl ExecutionReceipt {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        task_id: TaskId,
        contract_revision: u32,
        plan_id: PlanId,
        actual_duration_secs: u64,
        actual_usage: Vec<ResourceAmount>,
        outcome: ExecutionOutcome,
        recorded_at: OffsetDateTime,
    ) -> Self {
        Self {
            task_id,
            contract_revision,
            plan_id,
            actual_duration_secs,
            actual_usage,
            outcome,
            recorded_at,
            tool_call_count: 0,
            model: None,
            provider: None,
            task_features: None,
            reservations: None,
            regime: None,
        }
    }

    /// Attaches the tool-call count observed for the finalized session.
    pub fn with_tool_call_count(mut self, tool_call_count: u64) -> Self {
        self.tool_call_count = tool_call_count;
        self
    }

    /// Attaches the model identifier, if the harness's hook payload
    /// exposed one.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    /// Attaches the provider identifier, if the harness's hook payload
    /// exposed one. See field docs on [`Self::provider`] for why this is
    /// always `None` for Claude Code today.
    pub fn with_provider(mut self, provider: Option<String>) -> Self {
        self.provider = provider;
        self
    }

    /// Attaches the [`TaskFeatures`] the originating plan was estimated
    /// against, if any (HORO-1130).
    pub fn with_task_features(mut self, task_features: Option<TaskFeatures>) -> Self {
        self.task_features = task_features;
        self
    }

    /// Attaches reservation/release/overrun evidence for this task's
    /// resource envelope, if the reservation ledger was in use
    /// (HORO-1141).
    pub fn with_reservation_evidence(mut self, evidence: Option<ReservationEvidence>) -> Self {
        self.reservations = evidence;
        self
    }

    /// Attaches the execution regime this task finalized under
    /// (HORO-1671), if computed.
    pub fn with_regime(mut self, regime: Option<RegimeProvenance>) -> Self {
        self.regime = regime;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_plan::PlanId;

    #[test]
    fn receipt_links_task_and_plan() {
        let task_id = TaskId::new();
        let plan_id = PlanId::new();
        let receipt = ExecutionReceipt::new(
            task_id,
            1,
            plan_id,
            120,
            vec![ResourceAmount::Tokens(5000)],
            ExecutionOutcome::Completed {
                evidence: vec!["pr#1".to_string()],
            },
            OffsetDateTime::UNIX_EPOCH,
        );
        assert_eq!(receipt.task_id, task_id);
        assert_eq!(receipt.plan_id, plan_id);
    }
}
