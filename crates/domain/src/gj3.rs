//! GJ3 v1 per-task facts and cohort aggregation (ADR-0028 D8).
//!
//! Pure functions over already-settled inputs: no I/O, no clock, no ledger
//! access. The metadata-sync record (`schemas/sync/0.1`) carries these facts
//! and a receiver recomputes them, so this module must stay in lock-step with
//! `gj3_facts` / `aggregate` in `schemas/sync/0.1/validate.py`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The only definitions version this module implements.
pub const DEFINITIONS_VERSION: &str = "gj3-v1";

/// Outcome class as exposed on a sync record. `Unattested` means no outcome
/// authority reported (ADR-0017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeClass {
    Succeeded,
    Failed,
    Abandoned,
    Unattested,
}

/// Unit of an amount. Amounts in different units are never compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AmountUnit {
    UsdCents,
    Tokens,
}

/// A possibly-unknown amount (`value` is `None` when the basis is unknown).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Amount {
    pub value: Option<u64>,
    pub unit: AmountUnit,
}

/// Overrun classification (D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverrunClass {
    None,
    Rational,
    Avoidable,
    Unclassified,
    NotEvaluable,
}

/// Everything the per-task facts depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskInputs {
    pub outcome_class: OutcomeClass,
    pub duration_ms: u64,
    pub settled: Amount,
    pub admission_p90: Amount,
    pub duration_p90_ms: Option<u64>,
    pub loop_detected: bool,
    pub post_hoc_regret: Option<bool>,
    pub unauthorized_boundary_crossing: Option<bool>,
}

/// Per-task GJ3 facts. `None` on a tri-state means "not evaluable".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TaskFacts {
    pub on_budget: Option<bool>,
    pub on_time: Option<bool>,
    pub overrun_class: OverrunClass,
    /// `settled - admission_p90` when positive, `Some(0)` when within budget,
    /// `None` when not evaluable. In the unit shared by both amounts (USD
    /// cents on a priced task).
    pub overrun_amount: Option<u64>,
    /// `Some(true)` only when both budget and time P90 were met.
    pub p90_hit: Option<bool>,
}

/// Compute the GJ3 v1 facts for one task.
pub fn task_facts(i: &TaskInputs) -> TaskFacts {
    // A unit mismatch cannot be compared, so it is not evaluable rather than
    // guessed (the reference recomputation never sees one).
    let comparable = i.settled.unit == i.admission_p90.unit;
    let amounts = match (comparable, i.settled.value, i.admission_p90.value) {
        (true, Some(s), Some(p)) => Some((s, p)),
        _ => None,
    };
    let on_budget = amounts.map(|(s, p)| s <= p);
    let on_time = i.duration_p90_ms.map(|p| i.duration_ms <= p);
    let overrun_amount = amounts.map(|(s, p)| s.saturating_sub(p));

    let overrun_class = match on_budget {
        None => OverrunClass::NotEvaluable,
        Some(true) => OverrunClass::None,
        Some(false) => {
            if matches!(
                i.outcome_class,
                OutcomeClass::Failed | OutcomeClass::Abandoned
            ) || i.loop_detected
                || i.post_hoc_regret == Some(true)
            {
                OverrunClass::Avoidable
            // An unknown (`None`) boundary crossing is not "no crossing", so
            // a success with unknown crossing stays unclassified.
            } else if i.outcome_class == OutcomeClass::Succeeded
                && i.unauthorized_boundary_crossing == Some(false)
            {
                OverrunClass::Rational
            } else {
                OverrunClass::Unclassified
            }
        }
    };

    // D8 defines no combined "P90 hit"; the conservative reading is that
    // both P90 bounds held, and a known miss on either side is a miss.
    let p90_hit = match (on_budget, on_time) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    };

    TaskFacts {
        on_budget,
        on_time,
        overrun_class,
        overrun_amount,
        p90_hit,
    }
}

/// Coverage state of one capture source for a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageFlag {
    Covered,
    NotCovered,
    Unknown,
}

/// Coverage of the three capture sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub hooks: CoverageFlag,
    pub gateway: CoverageFlag,
    pub codex: CoverageFlag,
}

/// One task revision as the cohort aggregator sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CohortTask {
    pub installation_id: String,
    pub task_id: String,
    pub revision: u64,
    pub outcome_class: OutcomeClass,
    pub facts: TaskFacts,
    pub coverage: Coverage,
}

/// Counts of a tri-state metric. Numerator and denominator are always shown:
/// `met + not_met` is the denominator, `not_evaluable` is excluded and
/// reported beside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RatioCounts {
    pub met: u64,
    pub not_met: u64,
    pub not_evaluable: u64,
}

impl RatioCounts {
    fn add(&mut self, v: Option<bool>) {
        match v {
            Some(true) => self.met += 1,
            Some(false) => self.not_met += 1,
            None => self.not_evaluable += 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OverrunCounts {
    /// `rational + avoidable + unclassified`; excludes `none` and
    /// `not_evaluable`.
    pub total: u64,
    pub rational: u64,
    pub avoidable: u64,
    pub unclassified: u64,
    pub not_evaluable: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OutcomeCounts {
    pub succeeded: u64,
    pub failed: u64,
    pub abandoned: u64,
    pub unattested: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CoverageCounts {
    pub covered: u64,
    pub not_covered: u64,
    pub unknown: u64,
}

impl CoverageCounts {
    fn add(&mut self, f: CoverageFlag) {
        match f {
            CoverageFlag::Covered => self.covered += 1,
            CoverageFlag::NotCovered => self.not_covered += 1,
            CoverageFlag::Unknown => self.unknown += 1,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct CoverageSummary {
    pub hooks: CoverageCounts,
    pub gateway: CoverageCounts,
    pub codex: CoverageCounts,
}

/// Cohort aggregate; serialises to the `cohort-basic.expected.json` shape
/// (minus the fixture-only `synthetic` marker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CohortAggregate {
    pub definitions_version: &'static str,
    pub tasks_counted: u64,
    pub superseded_revisions_ignored: u64,
    pub on_budget: RatioCounts,
    pub on_time: RatioCounts,
    pub overruns: OverrunCounts,
    pub outcomes: OutcomeCounts,
    pub coverage: CoverageSummary,
    pub sync_gap_count: u64,
}

/// Accumulates task revisions and sync-gap deltas into a [`CohortAggregate`].
#[derive(Debug, Default)]
pub struct CohortAggregator {
    seen: u64,
    sync_gap_count: u64,
    latest: BTreeMap<(String, String), CohortTask>,
}

impl CohortAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one task revision. Only the highest revision per
    /// `(installation_id, task_id)` is counted; on an equal revision the
    /// first one seen wins.
    pub fn add_task(&mut self, task: CohortTask) {
        self.seen += 1;
        let key = (task.installation_id.clone(), task.task_id.clone());
        match self.latest.get(&key) {
            Some(existing) if existing.revision >= task.revision => {}
            _ => {
                self.latest.insert(key, task);
            }
        }
    }

    /// Add a batch's `sync_gap.count` (a per-batch delta, summed here).
    pub fn add_sync_gap(&mut self, count: u64) {
        self.sync_gap_count += count;
    }

    pub fn finish(&self) -> CohortAggregate {
        let counted = self.latest.len() as u64;
        let mut agg = CohortAggregate {
            definitions_version: DEFINITIONS_VERSION,
            tasks_counted: counted,
            superseded_revisions_ignored: self.seen - counted,
            on_budget: RatioCounts::default(),
            on_time: RatioCounts::default(),
            overruns: OverrunCounts::default(),
            outcomes: OutcomeCounts::default(),
            coverage: CoverageSummary::default(),
            sync_gap_count: self.sync_gap_count,
        };
        for t in self.latest.values() {
            agg.on_budget.add(t.facts.on_budget);
            agg.on_time.add(t.facts.on_time);
            match t.facts.overrun_class {
                OverrunClass::None => {}
                OverrunClass::Rational => agg.overruns.rational += 1,
                OverrunClass::Avoidable => agg.overruns.avoidable += 1,
                OverrunClass::Unclassified => agg.overruns.unclassified += 1,
                OverrunClass::NotEvaluable => agg.overruns.not_evaluable += 1,
            }
            match t.outcome_class {
                OutcomeClass::Succeeded => agg.outcomes.succeeded += 1,
                OutcomeClass::Failed => agg.outcomes.failed += 1,
                OutcomeClass::Abandoned => agg.outcomes.abandoned += 1,
                OutcomeClass::Unattested => agg.outcomes.unattested += 1,
            }
            agg.coverage.hooks.add(t.coverage.hooks);
            agg.coverage.gateway.add(t.coverage.gateway);
            agg.coverage.codex.add(t.coverage.codex);
        }
        agg.overruns.total =
            agg.overruns.rational + agg.overruns.avoidable + agg.overruns.unclassified;
        agg
    }
}
