//! Per-task amounts, coverage and GJ3 facts derived from a ledger task row
//! (ADR-0028 D5/D8).
//!
//! One derivation serves both the local dashboard and the metadata-sync
//! record, so the two can never disagree about what a task settled, held or
//! estimated. Pure: it reads a [`DashboardTaskRow`] and nothing else.

use libra_governor_domain::gj3::{
    self, AmountUnit, Coverage, CoverageFlag, OutcomeClass, TaskFacts, TaskInputs,
};
use libra_governor_domain::sync_record::{SyncAmount, SyncBasis, SyncSource};
use libra_governor_domain::{Estimate, ResourceAmount};

use crate::{DashboardTaskRow, USAGE_BASIS_FRESH_DEDUP_V1};

/// Facts that exist only once a receipt closed the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClosedTaskFacts {
    pub duration_ms: u64,
    /// The duration P90 the on-time fact was computed against: `None` when the recorded
    /// duration is corrupt (negative), so on-time is unknown. Sync reads this, not the
    /// view-level estimate, so the dashboard and the sync record cannot disagree.
    pub duration_p90_ms: Option<u64>,
    pub outcome: OutcomeClass,
    pub facts: TaskFacts,
    pub coverage: Coverage,
}

/// A task row mapped to the contract's amount shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFactsView {
    pub admission_p50: SyncAmount,
    pub admission_p90: SyncAmount,
    pub settled: SyncAmount,
    pub held: SyncAmount,
    pub outcome: OutcomeClass,
    pub coverage: Coverage,
    pub duration_p90_ms: Option<u64>,
    /// `Some` when the task has a receipt.
    pub closed: Option<ClosedTaskFacts>,
}

fn amount(
    value: Option<u64>,
    unit: AmountUnit,
    basis: SyncBasis,
    source: SyncSource,
) -> SyncAmount {
    // An invalid combination is reported as unknown, never guessed.
    SyncAmount::new(value, unit, basis, source).unwrap_or_else(|_| SyncAmount::unknown(unit))
}

fn estimate_amount(a: Option<&ResourceAmount>, basis: SyncBasis) -> SyncAmount {
    match a {
        Some(ResourceAmount::Tokens(n)) => {
            amount(Some(*n), AmountUnit::Tokens, basis, SyncSource::Estimator)
        }
        Some(ResourceAmount::UsdCents(c)) if *c >= 0 => amount(
            Some(*c as u64),
            AmountUnit::UsdCents,
            basis,
            SyncSource::Estimator,
        ),
        // Quota percent has no unit in the contract's amount enum.
        _ => SyncAmount::unknown(AmountUnit::Tokens),
    }
}

fn outcome_of(row: &DashboardTaskRow) -> OutcomeClass {
    match row.authoritative_outcome_kind.as_deref() {
        Some("completed") => OutcomeClass::Succeeded,
        Some("failed") => OutcomeClass::Failed,
        Some("aborted") => OutcomeClass::Abandoned,
        _ => OutcomeClass::Unattested,
    }
}

/// Only the capture source that wrote the receipt is `covered`; every other
/// source is `unknown` (the ledger does not record that it was absent).
fn coverage_of(provider: Option<&str>, has_receipt: bool) -> (Coverage, SyncSource) {
    let mut c = Coverage {
        hooks: CoverageFlag::Unknown,
        gateway: CoverageFlag::Unknown,
        codex: CoverageFlag::Unknown,
    };
    if !has_receipt {
        return (c, SyncSource::Unknown);
    }
    match provider {
        Some("claude-code") => {
            c.hooks = CoverageFlag::Covered;
            (c, SyncSource::HooksTranscript)
        }
        Some("codex") => {
            c.codex = CoverageFlag::Covered;
            (c, SyncSource::Codex)
        }
        _ => (c, SyncSource::Unknown),
    }
}

/// Derive the amounts, coverage and GJ3 facts of one task row.
pub fn task_facts_view(row: &DashboardTaskRow) -> TaskFactsView {
    let estimate: Option<Estimate> = row
        .plan_estimate_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let p50 = estimate_amount(
        estimate.as_ref().and_then(|e| e.resource_p50.as_ref()),
        SyncBasis::EstimateP50,
    );
    let p90 = estimate_amount(
        estimate.as_ref().and_then(|e| e.resource_p90.as_ref()),
        SyncBasis::EstimateP90,
    );
    let (coverage, token_source) = coverage_of(
        row.receipt.as_ref().and_then(|r| r.provider.as_deref()),
        row.receipt.is_some(),
    );
    let outcome = outcome_of(row);

    // Settled: only fresh-dedup token usage is comparable (migration 0019);
    // anything else is unknown, never rescaled and never 0.
    let settled = match &row.receipt {
        Some(r) if r.usage_basis.as_deref() == Some(USAGE_BASIS_FRESH_DEDUP_V1) => {
            let usage: Vec<ResourceAmount> =
                serde_json::from_str(&r.actual_usage_json).unwrap_or_default();
            let tokens: Vec<u64> = usage
                .iter()
                .filter_map(|a| match a {
                    ResourceAmount::Tokens(n) => Some(*n),
                    _ => None,
                })
                .collect();
            if tokens.is_empty() {
                SyncAmount::unknown(p90.unit)
            } else {
                let total = tokens.iter().fold(0u64, |a, n| a.saturating_add(*n));
                amount(
                    Some(total),
                    AmountUnit::Tokens,
                    SyncBasis::Tokens,
                    token_source,
                )
            }
        }
        _ => SyncAmount::unknown(p90.unit),
    };
    // Per-task holds are not read from the ledger yet (gap).
    let held = SyncAmount::unknown(settled.unit);

    let duration_p90_ms = estimate
        .as_ref()
        .and_then(|e| e.duration_p90_secs)
        .map(|s| s.saturating_mul(1000));
    let closed = row.receipt.as_ref().map(|r| {
        // A negative recorded duration is corrupt data, not "zero milliseconds": keep the
        // shown duration at 0 but pass no duration P90, so on-time is unknown, not met.
        let duration_valid = r.actual_duration_secs >= 0;
        let gated_p90_ms = if duration_valid {
            duration_p90_ms
        } else {
            None
        };
        let duration_ms = u64::try_from(r.actual_duration_secs.max(0))
            .unwrap_or(0)
            .saturating_mul(1000);
        let facts = gj3::task_facts(&TaskInputs {
            outcome_class: outcome,
            duration_ms,
            settled: gj3::Amount {
                value: settled.value,
                unit: settled.unit,
            },
            admission_p90: gj3::Amount {
                value: p90.value,
                unit: p90.unit,
            },
            duration_p90_ms: if duration_valid {
                duration_p90_ms
            } else {
                None
            },
            // The ledger records no post-hoc regret or boundary crossing (unknown). Loop
            // detection is passed as `false` (not detected): the gj3 input has no unknown
            // state for it, so a possible_tool_loop replan never makes a task 'avoidable'.
            // Mapping loops to the overrun class is the pending founder decision (F1/F3).
            loop_detected: false,
            post_hoc_regret: None,
            unauthorized_boundary_crossing: None,
        });
        ClosedTaskFacts {
            duration_ms,
            duration_p90_ms: gated_p90_ms,
            outcome,
            facts,
            coverage,
        }
    });

    TaskFactsView {
        admission_p50: p50,
        admission_p90: p90,
        settled,
        held,
        outcome,
        coverage,
        duration_p90_ms,
        closed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DashboardReceipt, OutcomeProvenance};

    fn row(receipt: Option<DashboardReceipt>, outcome: Option<&str>) -> DashboardTaskRow {
        DashboardTaskRow {
            task_id: "t".into(),
            created_at: "2026-11-10T09:00:00Z".into(),
            plan_estimate_json: None,
            receipt,
            authoritative_outcome_kind: outcome.map(str::to_string),
            outcome_provenance: OutcomeProvenance::default(),
        }
    }

    fn receipt(usage: &str, basis: Option<&str>, provider: Option<&str>) -> DashboardReceipt {
        DashboardReceipt {
            recorded_at: "2026-11-10T09:10:00Z".into(),
            actual_duration_secs: 60,
            actual_usage_json: usage.into(),
            usage_basis: basis.map(str::to_string),
            provider: provider.map(str::to_string),
        }
    }

    #[test]
    fn estimate_amount_never_invents_a_value() {
        assert!(estimate_amount(None, SyncBasis::EstimateP90)
            .value
            .is_none());
        assert!(estimate_amount(
            Some(&ResourceAmount::QuotaPercent(5.0)),
            SyncBasis::EstimateP90
        )
        .value
        .is_none());
        let a = estimate_amount(Some(&ResourceAmount::Tokens(7)), SyncBasis::EstimateP90);
        assert_eq!(a.value, Some(7));
        assert_eq!(a.basis, SyncBasis::EstimateP90);
        assert_eq!(a.source, SyncSource::Estimator);
    }

    #[test]
    fn the_sync_path_never_emits_a_negative_amount() {
        // A negative estimate is not representable in the unsigned sync amount:
        // it becomes unknown (null value, basis and source `unknown`).
        let a = estimate_amount(Some(&ResourceAmount::UsdCents(-5)), SyncBasis::EstimateP90);
        assert_eq!(a, SyncAmount::unknown(AmountUnit::Tokens));
        let ok = estimate_amount(Some(&ResourceAmount::UsdCents(5)), SyncBasis::EstimateP90);
        assert_eq!(ok.value, Some(5));
        assert_eq!(ok.unit, AmountUnit::UsdCents);
    }

    #[test]
    fn an_open_task_has_no_closed_facts() {
        assert!(task_facts_view(&row(None, None)).closed.is_none());
    }

    #[test]
    fn settled_is_known_only_for_fresh_dedup_usage() {
        let usage = serde_json::to_string(&vec![ResourceAmount::Tokens(10)]).unwrap();
        let fresh = receipt(
            &usage,
            Some(USAGE_BASIS_FRESH_DEDUP_V1),
            Some("claude-code"),
        );
        let v = task_facts_view(&row(Some(fresh), Some("completed")));
        assert_eq!(v.settled.value, Some(10));
        assert_eq!(v.settled.source, SyncSource::HooksTranscript);
        assert_eq!(v.outcome, OutcomeClass::Succeeded);
        assert_eq!(v.coverage.hooks, CoverageFlag::Covered);
        let legacy = receipt(&usage, None, Some("claude-code"));
        let v = task_facts_view(&row(Some(legacy), None));
        assert_eq!(v.settled.value, None);
        assert_eq!(v.settled.basis, SyncBasis::Unknown);
        assert_eq!(v.outcome, OutcomeClass::Unattested);
    }
    #[test]
    fn a_negative_recorded_duration_never_counts_as_on_time() {
        let usage = serde_json::to_string(&vec![ResourceAmount::Tokens(10)]).unwrap();
        let mk = |secs: i64| {
            let mut r = receipt(
                &usage,
                Some(USAGE_BASIS_FRESH_DEDUP_V1),
                Some("claude-code"),
            );
            r.actual_duration_secs = secs;
            let mut row = row(Some(r), Some("completed"));
            let mut estimate = Estimate::cold_start();
            estimate.duration_p90_secs = Some(60);
            row.plan_estimate_json = Some(serde_json::to_string(&estimate).unwrap());
            task_facts_view(&row).closed.unwrap()
        };
        // `on_time` and the P90 the sync record is built from must move together: the sync
        // path reads `closed.duration_p90_ms`, so a corrupt duration is unknown in both.
        let ok = mk(30);
        assert_eq!(
            ok.facts.on_time,
            Some(true),
            "control: a valid in-budget duration is on time"
        );
        assert_eq!(ok.duration_p90_ms, Some(60_000));
        assert_eq!(
            mk(90).facts.on_time,
            Some(false),
            "control: a valid long duration is late"
        );
        let bad = mk(-5);
        assert_eq!(
            bad.facts.on_time, None,
            "corrupt duration is unknown, not 0 ms and on time"
        );
        assert_eq!(
            bad.duration_p90_ms, None,
            "sync must receive no P90 for a corrupt duration"
        );
    }
}
