use libra_governor_domain::{
    Admission, CompletionContract, CompletionCriterion, Estimate, ExecutionEvent,
    ExecutionEventKind, ExecutionOutcome, ExecutionPlan, ExecutionReceipt, ExternalRef, PlanId,
    RegimeProvenance, ReplanId, ReplanReason, ReplanRecord, ResourceAmount, TaskFeatures, TaskId,
    TaskIdentity,
};
use rusqlite::OptionalExtension;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{store::LedgerStore, LedgerError};

/// One task's full trajectory, reconstructed purely from SQLite: its
/// identity, every recorded event (in order), every contract revision,
/// every plan, and every receipt. This is the acceptance-critical
/// "receipt query" — it never needs to parse a chat transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskTrajectory {
    pub task: TaskIdentity,
    pub events: Vec<ExecutionEvent>,
    pub contracts: Vec<CompletionContract>,
    pub plans: Vec<ExecutionPlan>,
    pub receipts: Vec<ExecutionReceipt>,
}

fn parse_time(s: &str) -> Result<time::OffsetDateTime, LedgerError> {
    time::OffsetDateTime::parse(s, &Rfc3339)
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

/// `SELECT` of the receipt columns [`LedgerStore::receipts_for_estimation_scoped`] parses,
/// plus the `rowid` that de-duplicates and orders the merged windows.
macro_rules! estimation_receipt_select {
    ($tail:expr) => {
        concat!(
            "SELECT rowid, task_id, plan_id, contract_revision, actual_duration_secs,
                    actual_usage_json, outcome_json, recorded_at, tool_call_count, model, provider,
                    task_features_json, reservation_evidence_json, regime_json, usage_basis
             FROM receipts ",
            $tail
        )
    };
}

/// The newest receipts of any repository. `recorded_at DESC, rowid DESC` is served by
/// `idx_receipts_recorded_at` (migration 29): SQLite reads `?1` index entries, never the table.
pub(crate) const RECEIPTS_GLOBAL_SQL: &str =
    estimation_receipt_select!("ORDER BY recorded_at DESC, rowid DESC LIMIT ?1");

/// The repository key of a receipt, as indexed by `idx_receipts_repo_recorded_at` (migration 30).
/// Guarded by `json_valid` because `json_extract` raises on malformed JSON (an empty string has
/// been seen in a real ledger); such a row yields NULL and matches no repository. The text must
/// stay identical to migration 30's, or SQLite will not select the index.
macro_rules! repo_key_expr {
    () => {
        "CASE WHEN json_valid(task_features_json)
              THEN json_extract(task_features_json, '$.repo_key') END"
    };
}

/// The newest receipts of one repository (`?2`), served by `idx_receipts_repo_recorded_at`
/// (migration 30). The ladder's three narrowest tiers match only within a repository, so
/// reading these keeps a rarely used repository's estimate whole.
pub(crate) const RECEIPTS_REPO_SQL: &str = estimation_receipt_select!(concat!(
    "WHERE ",
    repo_key_expr!(),
    " = ?2 ORDER BY recorded_at DESC, rowid DESC LIMIT ?1"
));

/// The same two windows as above, but only what the tool-call path needs.
pub(crate) const TOOL_CALLS_GLOBAL_SQL: &str =
    "SELECT rowid, recorded_at, task_features_json, tool_call_count
     FROM receipts ORDER BY recorded_at DESC, rowid DESC LIMIT ?1";
pub(crate) const TOOL_CALLS_REPO_SQL: &str = concat!(
    "SELECT rowid, recorded_at, task_features_json, tool_call_count FROM receipts WHERE ",
    repo_key_expr!(),
    " = ?2 ORDER BY recorded_at DESC, rowid DESC LIMIT ?1"
);

/// SQLite's `LIMIT` is a signed 64-bit integer.
fn window_to_sql_limit(window: usize) -> i64 {
    i64::try_from(window).unwrap_or(i64::MAX)
}

/// Merges the global and the per-repository window into one oldest-first list.
/// A receipt in both windows appears once; the order is `(recorded_at, rowid)`, the same
/// order the indexes serve, so the same ledger always yields the same sequence.
fn merge_windows<T>(global: Vec<(i64, String, T)>, repo: Vec<(i64, String, T)>) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    let mut rows: Vec<(String, i64, T)> = global
        .into_iter()
        .chain(repo)
        .filter(|(rowid, _, _)| seen.insert(*rowid))
        .map(|(rowid, recorded_at, payload)| (recorded_at, rowid, payload))
        .collect();
    rows.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
    rows.into_iter().map(|(_, _, payload)| payload).collect()
}

/// Deserializes a nullable `task_features_json` column value into an
/// `Option<TaskFeatures>`. `None` means "genuinely no features recorded"
/// (a pre-HORO-1130 row), not a deserialize failure. A real production
/// ledger was found (HORO-1689 real-DogFood evidence) to contain at
/// least one row where this column holds an empty string rather than
/// SQL `NULL` (an older binary's serialization, predating this
/// function's own doc-commented "genuinely absent" contract) — treated
/// the same as absent, not as a parse failure, so one historical row
/// does not abort every query over the whole ledger.
fn parse_task_features(json: Option<String>) -> Result<Option<TaskFeatures>, LedgerError> {
    json.filter(|s| !s.trim().is_empty())
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

/// Raw `plans` row shape for [`LedgerStore::get_plan`]: `(task_id,
/// contract_revision, recon_snapshot_ref, created_at, estimate_json,
/// task_features_json, replaces_plan_id, replan_reason_json,
/// admission_json)`.
type PlanRow = (
    String,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Deserializes a nullable `replan_reason_json` column value.
fn parse_replan_reason(json: Option<String>) -> Result<Option<ReplanReason>, LedgerError> {
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

/// Deserializes a nullable `admission_json` column value (HORO-1146).
/// `None` means "genuinely no admission recorded" (a pre-HORO-1146 row,
/// or a plan constructed without evaluating a policy), not a
/// deserialize failure.
fn parse_admission(json: Option<String>) -> Result<Option<Admission>, LedgerError> {
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

/// Parses a nullable `replaces_plan_id` column value into an
/// `Option<PlanId>`.
fn parse_plan_id(id: Option<String>) -> Result<Option<PlanId>, LedgerError> {
    id.map(|s| {
        Uuid::parse_str(&s)
            .map(PlanId)
            .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
    })
    .transpose()
}

/// Deserializes a nullable `reservation_evidence_json` column value
/// (HORO-1141). `None` means "genuinely no reservation evidence
/// recorded" (a pre-HORO-1141 row, or a task with no `task_budgets`
/// row), not a deserialize failure.
fn parse_reservation_evidence(
    json: Option<String>,
) -> Result<Option<libra_governor_domain::ReservationEvidence>, LedgerError> {
    json.map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

/// Deserializes a nullable `regime_json` column value into an
/// `Option<RegimeProvenance>`. `None` means "genuinely no regime
/// recorded" (a pre-HORO-1671 row), not a deserialize failure. See
/// [`parse_task_features`] for why an empty string is treated the same
/// as absent rather than a parse failure.
fn parse_regime(json: Option<String>) -> Result<Option<RegimeProvenance>, LedgerError> {
    json.filter(|s| !s.trim().is_empty())
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
}

impl LedgerStore {
    /// Reconstructs one task's full trajectory: identity, ordered events,
    /// all contract revisions, all plans, and all receipts.
    pub fn task_trajectory(&self, task_id: TaskId) -> Result<TaskTrajectory, LedgerError> {
        let task_id_str = task_id.to_string();

        let task = self
            .conn
            .query_row(
                "SELECT external_ref_kind, external_ref_value FROM tasks WHERE task_id = ?1",
                [&task_id_str],
                |row| {
                    let kind: Option<String> = row.get(0)?;
                    let value: Option<String> = row.get(1)?;
                    Ok((kind, value))
                },
            )
            .map_err(|_| LedgerError::TaskNotFound(task_id_str.clone()))?;

        let external_ref = match (task.0.as_deref(), task.1) {
            (Some("jira"), Some(v)) => Some(ExternalRef::Jira(v)),
            (Some("github"), Some(v)) => Some(ExternalRef::GitHub(v)),
            (Some("other"), Some(v)) => Some(ExternalRef::Other(v)),
            _ => None,
        };
        let identity = TaskIdentity {
            id: task_id,
            external_ref,
        };

        let events = self.load_events(&task_id_str)?;
        let contracts = self.load_contracts(&task_id_str)?;
        let plans = self.load_plans(&task_id_str, task_id)?;
        let receipts = self.load_receipts(&task_id_str, task_id)?;

        Ok(TaskTrajectory {
            task: identity,
            events,
            contracts,
            plans,
            receipts,
        })
    }

    fn load_events(&self, task_id_str: &str) -> Result<Vec<ExecutionEvent>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT occurred_at, payload_json FROM events
             WHERE task_id = ?1 ORDER BY occurred_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([task_id_str], |row| {
            let occurred_at: String = row.get(0)?;
            let payload_json: String = row.get(1)?;
            Ok((occurred_at, payload_json))
        })?;

        let task_id = Uuid::parse_str(task_id_str)
            .map(TaskId)
            .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;

        let mut events = Vec::new();
        for row in rows {
            let (occurred_at, payload_json) = row?;
            let kind: ExecutionEventKind = serde_json::from_str(&payload_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            events.push(ExecutionEvent::new(
                task_id,
                parse_time(&occurred_at)?,
                kind,
            ));
        }
        Ok(events)
    }

    fn load_contracts(&self, task_id_str: &str) -> Result<Vec<CompletionContract>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT revision FROM contracts WHERE task_id = ?1 ORDER BY revision ASC")?;
        let revisions: Vec<u32> = stmt
            .query_map([task_id_str], |row| row.get::<_, i64>(0))?
            .map(|r| r.map(|v| v as u32))
            .collect::<Result<_, _>>()?;

        let mut criteria_stmt = self.conn.prepare(
            "SELECT description, required FROM contract_criteria
             WHERE task_id = ?1 AND revision = ?2 ORDER BY ordinal ASC",
        )?;

        let mut contracts = Vec::new();
        for revision in revisions {
            let criteria: Vec<CompletionCriterion> = criteria_stmt
                .query_map(rusqlite::params![task_id_str, revision], |row| {
                    Ok(CompletionCriterion {
                        description: row.get(0)?,
                        required: row.get(1)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            contracts.push(CompletionContract { revision, criteria });
        }
        Ok(contracts)
    }

    fn load_plans(
        &self,
        task_id_str: &str,
        task_id: TaskId,
    ) -> Result<Vec<ExecutionPlan>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, contract_revision, recon_snapshot_ref, created_at, estimate_json, task_features_json, replaces_plan_id, replan_reason_json, admission_json
             FROM plans WHERE task_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([task_id_str], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })?;

        let mut plans = Vec::new();
        for row in rows {
            let (
                id,
                contract_revision,
                recon_snapshot_ref,
                created_at,
                estimate_json,
                task_features_json,
                replaces_plan_id,
                replan_reason_json,
                admission_json,
            ) = row?;
            let id = Uuid::parse_str(&id)
                .map(PlanId)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let estimate: Option<Estimate> = estimate_json
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let task_features = parse_task_features(task_features_json)?;
            plans.push(ExecutionPlan {
                id,
                task_id,
                contract_revision: contract_revision as u32,
                recon_snapshot_ref,
                created_at: parse_time(&created_at)?,
                estimate,
                task_features,
                replaces: parse_plan_id(replaces_plan_id)?,
                replan_reason: parse_replan_reason(replan_reason_json)?,
                admission: parse_admission(admission_json)?,
            });
        }
        Ok(plans)
    }

    fn load_receipts(
        &self,
        task_id_str: &str,
        task_id: TaskId,
    ) -> Result<Vec<ExecutionReceipt>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, contract_revision, actual_duration_secs, actual_usage_json,
                    outcome_json, recorded_at, tool_call_count, model, provider, task_features_json,
                    reservation_evidence_json, regime_json
             FROM receipts WHERE task_id = ?1 ORDER BY recorded_at ASC",
        )?;
        let rows = stmt.query_map([task_id_str], |row| {
            let plan_id: String = row.get(0)?;
            let contract_revision: i64 = row.get(1)?;
            let actual_duration_secs: i64 = row.get(2)?;
            let actual_usage_json: String = row.get(3)?;
            let outcome_json: String = row.get(4)?;
            let recorded_at: String = row.get(5)?;
            let tool_call_count: i64 = row.get(6)?;
            let model: Option<String> = row.get(7)?;
            let provider: Option<String> = row.get(8)?;
            let task_features_json: Option<String> = row.get(9)?;
            let reservation_evidence_json: Option<String> = row.get(10)?;
            let regime_json: Option<String> = row.get(11)?;
            Ok((
                plan_id,
                contract_revision,
                actual_duration_secs,
                actual_usage_json,
                outcome_json,
                recorded_at,
                tool_call_count,
                model,
                provider,
                task_features_json,
                reservation_evidence_json,
                regime_json,
            ))
        })?;

        let mut receipts = Vec::new();
        for row in rows {
            let (
                plan_id,
                contract_revision,
                actual_duration_secs,
                usage_json,
                outcome_json,
                recorded_at,
                tool_call_count,
                model,
                provider,
                task_features_json,
                reservation_evidence_json,
                regime_json,
            ) = row?;
            let plan_id = Uuid::parse_str(&plan_id)
                .map(PlanId)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let actual_usage: Vec<ResourceAmount> = serde_json::from_str(&usage_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let outcome: ExecutionOutcome = serde_json::from_str(&outcome_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let task_features = parse_task_features(task_features_json)?;
            let reservations = parse_reservation_evidence(reservation_evidence_json)?;
            let regime = parse_regime(regime_json)?;

            receipts.push(ExecutionReceipt {
                task_id,
                contract_revision: contract_revision as u32,
                plan_id,
                actual_duration_secs: actual_duration_secs as u64,
                actual_usage,
                outcome,
                recorded_at: parse_time(&recorded_at)?,
                tool_call_count: tool_call_count as u64,
                model,
                provider,
                task_features,
                reservations,
                regime,
            });
        }
        Ok(receipts)
    }

    /// Returns the single [`ExecutionPlan`] with `plan_id`, if any.
    pub fn get_plan(&self, plan_id: PlanId) -> Result<Option<ExecutionPlan>, LedgerError> {
        let plan_id_str = plan_id.0.to_string();
        let row: Option<PlanRow> = self
            .conn
            .query_row(
                "SELECT task_id, contract_revision, recon_snapshot_ref, created_at, estimate_json, task_features_json, replaces_plan_id, replan_reason_json, admission_json
                 FROM plans WHERE id = ?1",
                [&plan_id_str],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .ok();

        let Some((
            task_id,
            contract_revision,
            recon_snapshot_ref,
            created_at,
            estimate_json,
            task_features_json,
            replaces_plan_id,
            replan_reason_json,
            admission_json,
        )) = row
        else {
            return Ok(None);
        };

        let task_id = Uuid::parse_str(&task_id)
            .map(TaskId)
            .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
        let estimate: Option<Estimate> = estimate_json
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
        let task_features = parse_task_features(task_features_json)?;

        Ok(Some(ExecutionPlan {
            id: plan_id,
            task_id,
            contract_revision: contract_revision as u32,
            recon_snapshot_ref,
            created_at: parse_time(&created_at)?,
            estimate,
            task_features,
            replaces: parse_plan_id(replaces_plan_id)?,
            replan_reason: parse_replan_reason(replan_reason_json)?,
            admission: parse_admission(admission_json)?,
        }))
    }

    /// Returns every [`ReplanRecord`] persisted for `task_id`, ordered
    /// oldest-first (HORO-1139) — a task's full replan history, queryable
    /// without reconstructing it from `plans` rows.
    pub fn replan_history_for_task(
        &self,
        task_id: TaskId,
    ) -> Result<Vec<ReplanRecord>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, prior_plan_id, new_plan_id, trigger, detail, remaining_estimate_json, created_at
             FROM replan_events WHERE task_id = ?1 ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([task_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })?;

        let mut records = Vec::new();
        for row in rows {
            let (id, prior_plan_id, new_plan_id, trigger_json, detail, remaining_json, created_at) =
                row?;
            records.push(ReplanRecord {
                id: Uuid::parse_str(&id)
                    .map(ReplanId)
                    .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?,
                task_id,
                prior_plan_id: Uuid::parse_str(&prior_plan_id)
                    .map(PlanId)
                    .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?,
                new_plan_id: Uuid::parse_str(&new_plan_id)
                    .map(PlanId)
                    .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?,
                reason: ReplanReason {
                    trigger: serde_json::from_str(&trigger_json)
                        .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?,
                    detail,
                },
                remaining_estimate: serde_json::from_str(&remaining_json)
                    .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?,
                created_at: parse_time(&created_at)?,
            });
        }
        Ok(records)
    }

    /// Checks one receipt identity without reading or changing its contents.
    pub fn receipt_exists(&self, task_id: TaskId, plan_id: PlanId) -> Result<bool, LedgerError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM receipts WHERE task_id = ?1 AND plan_id = ?2)",
            [task_id.0.to_string(), plan_id.0.to_string()],
            |row| row.get(0),
        )?)
    }

    /// Returns the currently `in_flight` plan for `session_id`, if any.
    /// Used by `Finalize` to find the estimate a Stop-hook receipt should
    /// be compared against.
    pub fn in_flight_plan_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<PlanId>, LedgerError> {
        let plan_id: Option<String> = self
            .conn
            .query_row(
                "SELECT plan_id FROM session_preflights
                 WHERE session_id = ?1 AND status = 'in_flight'
                 ORDER BY created_at DESC LIMIT 1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        plan_id
            .map(|s| {
                Uuid::parse_str(&s)
                    .map(PlanId)
                    .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))
            })
            .transpose()
    }

    /// Returns when the work `plan_id` belongs to actually began: the
    /// `created_at` of the root of its replan lineage, found by walking
    /// `replaces_plan_id` back to the plan that no other plan replaced.
    ///
    /// This is the anchor for a receipt's `actual_duration_secs`
    /// (HORO-1723). A replan supersedes the in-flight plan mid-turn, so
    /// the plan being finalized is often *not* the one the turn started
    /// with; measuring from it would under-report by however long the
    /// pre-replan work took. Walking to the lineage root measures the
    /// whole turn.
    ///
    /// Deliberately scoped to one lineage rather than to the session: a
    /// second prompt in the same session produces a fresh plan with
    /// `replaces_plan_id IS NULL` (only [`crate::LedgerStore`]'s replan
    /// path sets that column), so each turn anchors to its own start
    /// instead of accumulating every earlier turn's elapsed time plus
    /// the operator's idle time between them.
    ///
    /// `None` when `plan_id` does not exist. A lineage whose root row is
    /// missing (a partially pruned store) resolves to the deepest plan
    /// still present rather than failing, so a damaged history degrades
    /// to an under-estimate rather than to an error at `Finalize`.
    pub fn plan_lineage_started_at(
        &self,
        plan_id: PlanId,
    ) -> Result<Option<OffsetDateTime>, LedgerError> {
        // `depth` orders the walk so the last row is the furthest
        // ancestor reached. `LIMIT 64` bounds a lineage that is cyclic
        // through a corrupted `replaces_plan_id`: without it a cycle
        // would spin forever inside SQLite and wedge the Stop hook.
        //
        // Only `QueryReturnedNoRows` becomes `None`. A real SQLite
        // failure propagates: it would otherwise be indistinguishable
        // from "unknown plan" and fall back silently to a shorter
        // duration, which is exactly the class of quiet substitution
        // HORO-1723 is about.
        let created_at: Option<String> = match self.conn.query_row(
            "WITH RECURSIVE lineage(id, created_at, replaces_plan_id, depth) AS (
                     SELECT id, created_at, replaces_plan_id, 0
                       FROM plans WHERE id = ?1
                   UNION ALL
                     SELECT p.id, p.created_at, p.replaces_plan_id, lineage.depth + 1
                       FROM plans p
                       JOIN lineage ON p.id = lineage.replaces_plan_id
                      WHERE lineage.depth < 64
                 )
                 SELECT created_at FROM lineage ORDER BY depth DESC LIMIT 1",
            [plan_id.0.to_string()],
            |row| row.get(0),
        ) {
            Ok(value) => Some(value),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.into()),
        };
        created_at.map(|s| parse_time(&s)).transpose()
    }

    /// When this task last had a receipt written, if ever (HORO-1725).
    ///
    /// This is the lower bound of the window a host-usage measurement may
    /// claim, and the reason successive receipts tile a session's spend
    /// rather than sampling it. Everything up to the previous receipt was
    /// already recorded there and settled against its own reservations,
    /// so the window may not reach back past it; and because this is
    /// strictly *earlier* than the next turn's
    /// [`Self::plan_lineage_started_at`], nothing the host recorded
    /// between the two falls outside every window. Spend attributed to no
    /// receipt at all biases the estimator low just as surely as a
    /// fabricated amount biases it high.
    ///
    /// `None` means no receipt yet, in which case the caller's own window
    /// start (the plan lineage's beginning) is already correct.
    pub fn last_receipt_recorded_at(
        &self,
        task_id: TaskId,
    ) -> Result<Option<OffsetDateTime>, LedgerError> {
        use rusqlite::OptionalExtension;
        let recorded: Option<String> = self
            .conn
            .query_row(
                "SELECT MAX(recorded_at) FROM receipts WHERE task_id = ?1",
                [task_id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        recorded
            .map(|r| {
                OffsetDateTime::parse(&r, &Rfc3339).map_err(|e| {
                    LedgerError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    ))
                })
            })
            .transpose()
    }

    /// Returns the locally recorded [`ExecutionReceipt`]s that calibrate an
    /// estimate for a task in repository `repo_key` (the newest
    /// [`crate::ESTIMATION_HISTORY_WINDOW`] of any repository plus the newest
    /// [`crate::ESTIMATION_REPO_HISTORY_WINDOW`] of this one, see
    /// [`Self::receipts_for_estimation_scoped`]), paired with the [`TaskFeatures`]
    /// its originating plan was estimated against (`None` for a pre-HORO-1130
    /// receipt) — the sample set `libra-governor-estimator::estimate_bucketed`
    /// buckets and computes quantiles from.
    ///
    /// Previously (HORO-1126) this took an always-ignored `_task_class:
    /// Option<&str>` parameter: nothing in the schema classified tasks
    /// yet, so it was dead code by design. HORO-1130 activates real
    /// bucketing, so the parameter is replaced by the richer return type
    /// the estimator's ladder actually needs, rather than resurrecting an
    /// unused string-classifier parameter no caller ever had a value for.
    pub fn receipts_for_estimation(
        &self,
        repo_key: &str,
    ) -> Result<Vec<(Option<TaskFeatures>, ExecutionReceipt)>, LedgerError> {
        self.receipts_for_estimation_scoped(
            crate::ESTIMATION_HISTORY_WINDOW,
            Some((repo_key, crate::ESTIMATION_REPO_HISTORY_WINDOW)),
        )
    }

    /// The receipts that calibrate a live estimate: the newest `global_window`
    /// receipts of any repository, plus, when `repo` is `Some((key, n))`, the newest
    /// `n` receipts of repository `key`. At most `global_window + n` rows are read.
    ///
    /// "Newest" is by `recorded_at`, ties broken by insertion order (`rowid`), so the
    /// same ledger always yields the same set. A receipt in both windows appears once.
    /// The result is oldest first. Nothing is deleted or rewritten: older receipts stay
    /// in the ledger for audit, the calibration report and sync; they just no longer
    /// calibrate a live estimate.
    ///
    /// `usize::MAX` for `global_window` with `repo: None` reads the whole history (the
    /// replay tooling uses it).
    pub fn receipts_for_estimation_scoped(
        &self,
        global_window: usize,
        repo: Option<(&str, usize)>,
    ) -> Result<Vec<(Option<TaskFeatures>, ExecutionReceipt)>, LedgerError> {
        let global = self.read_estimation_receipts(RECEIPTS_GLOBAL_SQL, global_window, None)?;
        let repo_rows = match repo {
            Some((key, window)) if window > 0 => {
                self.read_estimation_receipts(RECEIPTS_REPO_SQL, window, Some(key))?
            }
            _ => Vec::new(),
        };
        Ok(merge_windows(global, repo_rows))
    }

    /// Runs one of the bounded receipt queries and parses its rows (newest first).
    #[allow(clippy::type_complexity)]
    fn read_estimation_receipts(
        &self,
        sql: &str,
        limit: usize,
        repo_key: Option<&str>,
    ) -> Result<Vec<(i64, String, (Option<TaskFeatures>, ExecutionReceipt))>, LedgerError> {
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Integer(window_to_sql_limit(limit))];
        if let Some(key) = repo_key {
            args.push(rusqlite::types::Value::Text(key.to_string()));
        }
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            let rowid: i64 = row.get(0)?;
            let task_id: String = row.get(1)?;
            let plan_id: String = row.get(2)?;
            let contract_revision: i64 = row.get(3)?;
            let actual_duration_secs: i64 = row.get(4)?;
            let actual_usage_json: String = row.get(5)?;
            let outcome_json: String = row.get(6)?;
            let recorded_at: String = row.get(7)?;
            let tool_call_count: i64 = row.get(8)?;
            let model: Option<String> = row.get(9)?;
            let provider: Option<String> = row.get(10)?;
            let task_features_json: Option<String> = row.get(11)?;
            let reservation_evidence_json: Option<String> = row.get(12)?;
            let regime_json: Option<String> = row.get(13)?;
            let usage_basis: Option<String> = row.get(14)?;
            Ok((
                rowid,
                task_id,
                plan_id,
                contract_revision,
                actual_duration_secs,
                actual_usage_json,
                outcome_json,
                recorded_at,
                tool_call_count,
                model,
                provider,
                task_features_json,
                reservation_evidence_json,
                regime_json,
                usage_basis,
            ))
        })?;

        let mut receipts = Vec::new();
        for row in rows {
            let (
                rowid,
                task_id,
                plan_id,
                contract_revision,
                actual_duration_secs,
                usage_json,
                outcome_json,
                recorded_at,
                tool_call_count,
                model,
                provider,
                task_features_json,
                reservation_evidence_json,
                regime_json,
                usage_basis,
            ) = row?;
            let task_id = Uuid::parse_str(&task_id)
                .map(TaskId)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let plan_id = Uuid::parse_str(&plan_id)
                .map(PlanId)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let mut actual_usage: Vec<ResourceAmount> = serde_json::from_str(&usage_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            // HORO-1727: usage recorded without a known denomination
            // (pre-dedup, ~2.15x inflated) is not comparable to today's
            // fresh-token figures. Withhold it from calibration instead of
            // rescaling it; the receipt still contributes its duration.
            if usage_basis.as_deref() != Some(crate::USAGE_BASIS_FRESH_DEDUP_V1) {
                actual_usage.clear();
            }
            let outcome: ExecutionOutcome = serde_json::from_str(&outcome_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            let task_features = parse_task_features(task_features_json)?;
            let reservations = parse_reservation_evidence(reservation_evidence_json)?;
            let regime = parse_regime(regime_json)?;

            receipts.push((
                rowid,
                recorded_at.clone(),
                (
                    task_features.clone(),
                    ExecutionReceipt {
                        task_id,
                        contract_revision: contract_revision as u32,
                        plan_id,
                        actual_duration_secs: actual_duration_secs as u64,
                        actual_usage,
                        outcome,
                        recorded_at: parse_time(&recorded_at)?,
                        tool_call_count: tool_call_count as u64,
                        model,
                        provider,
                        task_features,
                        reservations,
                        regime,
                    },
                ),
            ));
        }
        Ok(receipts)
    }

    /// The `(task features, tool-call count)` of the same receipts
    /// [`Self::receipts_for_estimation`] reads, without parsing any usage, outcome,
    /// regime or reservation JSON.
    ///
    /// `Request::ToolInvoked` needs only these two columns to decide whether a
    /// tool-call count is unusual, and it runs on every tool call, so reading and
    /// parsing the full receipt there was the dominant cost (HORO-3169).
    pub fn tool_call_history_for_estimation(
        &self,
        repo_key: &str,
    ) -> Result<Vec<(Option<TaskFeatures>, u64)>, LedgerError> {
        let global = self.read_tool_call_history(
            TOOL_CALLS_GLOBAL_SQL,
            crate::ESTIMATION_HISTORY_WINDOW,
            None,
        )?;
        let repo = if crate::ESTIMATION_REPO_HISTORY_WINDOW > 0 {
            self.read_tool_call_history(
                TOOL_CALLS_REPO_SQL,
                crate::ESTIMATION_REPO_HISTORY_WINDOW,
                Some(repo_key),
            )?
        } else {
            Vec::new()
        };
        Ok(merge_windows(global, repo))
    }

    #[allow(clippy::type_complexity)]
    fn read_tool_call_history(
        &self,
        sql: &str,
        limit: usize,
        repo_key: Option<&str>,
    ) -> Result<Vec<(i64, String, (Option<TaskFeatures>, u64))>, LedgerError> {
        let mut args: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Integer(window_to_sql_limit(limit))];
        if let Some(key) = repo_key {
            args.push(rusqlite::types::Value::Text(key.to_string()));
        }
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            let rowid: i64 = row.get(0)?;
            let recorded_at: String = row.get(1)?;
            let task_features_json: Option<String> = row.get(2)?;
            let tool_call_count: i64 = row.get(3)?;
            Ok((rowid, recorded_at, task_features_json, tool_call_count))
        })?;
        let mut history = Vec::new();
        for row in rows {
            let (rowid, recorded_at, task_features_json, tool_call_count) = row?;
            history.push((
                rowid,
                recorded_at,
                (
                    parse_task_features(task_features_json)?,
                    tool_call_count as u64,
                ),
            ));
        }
        Ok(history)
    }

    /// Joins every locally recorded [`ExecutionReceipt`] back to the
    /// [`Estimate`] its originating plan was actually made from — the
    /// "receipt vs. its own estimate" pairing nothing before HORO-1132
    /// computed. Rows are dropped (never fabricated) when the plan they
    /// point at carries no estimate at all (a plan predating HORO-1126,
    /// impossible in a fresh MVP 2.0 database but not in one upgraded in
    /// place) or when the estimate is a cold-start one: a cold-start
    /// estimate has no real bounds to be "inside" of, so including it
    /// would be measuring nothing — the exact failure mode that made the
    /// HORO-1127 validation corpus unusable as calibration evidence.
    ///
    /// Returns the kept pairs (ordered by `recorded_at` ascending) plus
    /// the count of dropped rows, so the caller can surface that count
    /// rather than silently discarding it.
    pub fn calibration_pairs(&self) -> Result<(Vec<CalibrationPair>, usize), LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT r.actual_duration_secs, r.recorded_at, r.task_features_json, p.estimate_json,
                    r.regime_json
             FROM receipts r JOIN plans p ON r.plan_id = p.id
             ORDER BY r.recorded_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let actual_duration_secs: i64 = row.get(0)?;
            let recorded_at: String = row.get(1)?;
            let task_features_json: Option<String> = row.get(2)?;
            let estimate_json: Option<String> = row.get(3)?;
            let regime_json: Option<String> = row.get(4)?;
            Ok((
                actual_duration_secs,
                recorded_at,
                task_features_json,
                estimate_json,
                regime_json,
            ))
        })?;

        let mut pairs = Vec::new();
        let mut dropped = 0usize;
        for row in rows {
            let (actual_duration_secs, recorded_at, task_features_json, estimate_json, regime_json) =
                row?;

            let Some(estimate_json) = estimate_json.filter(|s| !s.trim().is_empty()) else {
                dropped += 1;
                continue;
            };
            let estimate: Estimate = serde_json::from_str(&estimate_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            if estimate.cold_start {
                dropped += 1;
                continue;
            }

            let task_features = parse_task_features(task_features_json)?;
            let regime = parse_regime(regime_json)?;

            pairs.push(CalibrationPair {
                estimate,
                actual_duration_secs: actual_duration_secs as u64,
                task_features,
                recorded_at: parse_time(&recorded_at)?,
                regime,
            });
        }
        Ok((pairs, dropped))
    }

    /// Coarse, privacy-safe aggregate counts over this ledger's entire
    /// history (HORO-1154's `evidence-report` CLI command). Every number
    /// here is a `COUNT(*)`-style aggregate or a parsed
    /// [`Admission`]/[`ReplanRecord`] variant tag — never a task
    /// description, prompt fragment, tool argument, or any other content
    /// field. See `crates/cli/src/evidence_report_cmd.rs` for the caller
    /// and its own no-network-call, opt-in-gated contract.
    pub fn evidence_aggregates(&self) -> Result<EvidenceAggregates, LedgerError> {
        let task_count: u64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM tasks", [], |row| row.get(0))?;

        // Every `plans` row with no `replaces_plan_id` is an original
        // preflight plan (HORO-1146's `plan_admission` migration doc);
        // one with a `replaces_plan_id` is a replan-produced plan,
        // counted separately below via `replan_events` (the durable,
        // purpose-built replan history table).
        let preflight_count: u64 = self.conn.query_row(
            "SELECT COUNT(*) FROM plans WHERE replaces_plan_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        let replan_count: u64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM replan_events", [], |row| row.get(0))?;

        let completed_task_count: u64 =
            self.conn
                .query_row("SELECT COUNT(DISTINCT task_id) FROM receipts", [], |row| {
                    row.get(0)
                })?;
        let completed_execution_count: u64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM receipts", [], |row| row.get(0))?;

        let mut admission_admit_count = 0u64;
        let mut admission_deny_count = 0u64;
        let mut admission_approval_required_count = 0u64;
        let mut admission_unrecorded_count = 0u64;
        {
            let mut stmt = self
                .conn
                .prepare("SELECT admission_json FROM plans WHERE replaces_plan_id IS NULL")?;
            let rows = stmt.query_map([], |row| row.get::<_, Option<String>>(0))?;
            for row in rows {
                match parse_admission(row?)? {
                    None => admission_unrecorded_count += 1,
                    Some(Admission::Admit) => admission_admit_count += 1,
                    Some(Admission::Deny(_)) => admission_deny_count += 1,
                    Some(Admission::ApprovalRequired(_)) => admission_approval_required_count += 1,
                }
            }
        }

        let earliest_task_created_at: Option<String> =
            self.conn
                .query_row("SELECT MIN(created_at) FROM tasks", [], |row| row.get(0))?;

        Ok(EvidenceAggregates {
            task_count,
            preflight_count,
            replan_count,
            completed_task_count,
            completed_execution_count,
            admission_admit_count,
            admission_deny_count,
            admission_approval_required_count,
            admission_unrecorded_count,
            earliest_task_created_at,
        })
    }

    /// One row per original (non-replan) preflight plan that carries a
    /// `dogfood_event_id` (HORO-1376) — the DogFood evidence adapter's
    /// (`crates/evidence-adapter`) read-only source for plan/admission
    /// evidence records. Rows with `dogfood_event_id IS NULL` (written
    /// before migration 0010 existed) are skipped entirely rather than
    /// backfilled with a fabricated id — see that migration's header.
    ///
    /// `has_receipt` is computed via a correlated lookup against
    /// `receipts.plan_id` so the adapter can distinguish "admission
    /// verdict recorded, work actually executed" from "recorded, never
    /// executed" without a second query per plan.
    pub fn dogfood_plan_records(&self) -> Result<Vec<DogfoodPlanRecord>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT p.dogfood_event_id, p.task_id, p.created_at, p.dogfood_ingested_at,
                    p.dogfood_origin_profile, p.admission_json,
                    EXISTS(SELECT 1 FROM receipts r WHERE r.plan_id = p.id) AS has_receipt
             FROM plans p
             WHERE p.replaces_plan_id IS NULL AND p.dogfood_event_id IS NOT NULL
             ORDER BY p.created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, bool>(6)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (
                event_id,
                task_id,
                created_at,
                ingested_at,
                origin_profile,
                admission_json,
                has_receipt,
            ) = row?;
            out.push(DogfoodPlanRecord {
                event_id,
                task_id,
                occurred_at: parse_time(&created_at)?,
                ingested_at: ingested_at.map(|s| parse_time(&s)).transpose()?,
                origin_profile,
                admission: parse_admission(admission_json)?,
                has_receipt,
            });
        }
        Ok(out)
    }

    /// One row per execution receipt that carries a `dogfood_event_id`
    /// (HORO-1376) — the DogFood evidence adapter's read-only source for
    /// non-replayable-operation evidence records (ADR-0012 §7.1). Rows
    /// with `dogfood_event_id IS NULL` are skipped for the same reason as
    /// [`Self::dogfood_plan_records`].
    pub fn dogfood_receipt_records(&self) -> Result<Vec<DogfoodReceiptRecord>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT dogfood_event_id, task_id, recorded_at, dogfood_ingested_at,
                    dogfood_origin_profile, actual_usage_json
             FROM receipts
             WHERE dogfood_event_id IS NOT NULL
             ORDER BY recorded_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (event_id, task_id, recorded_at, ingested_at, origin_profile, actual_usage_json) =
                row?;
            let actual_usage: Vec<ResourceAmount> = serde_json::from_str(&actual_usage_json)
                .map_err(|_| LedgerError::Sqlite(rusqlite::Error::InvalidQuery))?;
            out.push(DogfoodReceiptRecord {
                event_id,
                task_id,
                occurred_at: parse_time(&recorded_at)?,
                ingested_at: ingested_at.map(|s| parse_time(&s)).transpose()?,
                origin_profile,
                actual_usage,
            });
        }
        Ok(out)
    }
}

/// One preflight/admission record read back for the DogFood evidence
/// adapter (HORO-1376). Every field here already exists in the ledger's
/// native schema or is a capture-time stamp added by migration 0010 —
/// this struct adds no new source of truth, it only names the subset the
/// adapter needs so it does not have to depend on `plans`' full row
/// shape or re-implement [`parse_admission`].
#[derive(Debug, Clone, PartialEq)]
pub struct DogfoodPlanRecord {
    /// Stable, capture-time-generated identity (ADR-0012 §3 `event_id`).
    pub event_id: String,
    pub task_id: String,
    /// The plan's own `created_at` — ADR-0012 §3 `occurred_at`.
    pub occurred_at: time::OffsetDateTime,
    /// Capture-time stamp, written strictly after the row's durable
    /// insert returned — ADR-0012 §3 `ingested_at`. `None` only for a
    /// pre-migration-0010 row that somehow also carries a
    /// `dogfood_event_id` (should not occur in practice; the adapter
    /// treats it the same as any other missing timestamp).
    pub ingested_at: Option<time::OffsetDateTime>,
    /// Profile captured at insert time — ADR-0012 §3 `origin_profile`.
    /// `None` for a row written before this stamp existed.
    pub origin_profile: Option<String>,
    pub admission: Option<Admission>,
    /// Whether a receipt exists for this plan's id — used to derive
    /// `actual_action` without ever inferring `deny`/`warn` as something
    /// that "actually happened" (see `evidence-adapter::adapter` docs).
    pub has_receipt: bool,
}

/// One execution receipt record read back for the DogFood evidence
/// adapter (HORO-1376) — see [`DogfoodPlanRecord`] docs for the general
/// shape rationale.
#[derive(Debug, Clone, PartialEq)]
pub struct DogfoodReceiptRecord {
    pub event_id: String,
    pub task_id: String,
    /// The receipt's own `recorded_at` — ADR-0012 §3 `occurred_at`.
    pub occurred_at: time::OffsetDateTime,
    pub ingested_at: Option<time::OffsetDateTime>,
    pub origin_profile: Option<String>,
    /// Verbatim `actual_usage` — never re-derived or estimated from
    /// `tool_call_count` (see the adapter's non-fabrication test).
    pub actual_usage: Vec<ResourceAmount>,
}

/// Coarse, privacy-safe aggregate counts returned by
/// [`LedgerStore::evidence_aggregates`]. Every field is a count, a
/// timestamp, or an admission-outcome tally — deliberately shaped so it
/// is structurally impossible for this type to carry a prompt fragment,
/// file path, or tool-output string.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EvidenceAggregates {
    /// Total distinct tasks this ledger has ever recorded.
    pub task_count: u64,
    /// Original (non-replan) preflight plans — one per admission attempt.
    pub preflight_count: u64,
    /// Replan events recorded in `replan_events` (auto or material-event
    /// triggered), across all tasks.
    pub replan_count: u64,
    /// Distinct tasks with at least one finalized Execution Receipt.
    pub completed_task_count: u64,
    /// Total Execution Receipts recorded (a task can in principle gain
    /// more than one plan/receipt pair across replans and restarts, so
    /// this can exceed `completed_task_count`).
    pub completed_execution_count: u64,
    /// Preflight (non-replan) plans whose recorded admission was `Admit`.
    pub admission_admit_count: u64,
    /// Preflight (non-replan) plans whose recorded admission was `Deny`.
    pub admission_deny_count: u64,
    /// Preflight (non-replan) plans whose recorded admission was
    /// `ApprovalRequired`.
    pub admission_approval_required_count: u64,
    /// Preflight (non-replan) plans with no recorded admission at all —
    /// a pre-HORO-1146 row, or a plan constructed without evaluating a
    /// policy. Reported explicitly rather than silently folded into one
    /// of the other buckets.
    pub admission_unrecorded_count: u64,
    /// RFC 3339 timestamp of this ledger's earliest recorded task, if
    /// any — the closest honest proxy this ledger has for "install
    /// date" (the ledger file's own creation time is a filesystem
    /// property `evidence-report` reports separately, not from here).
    pub earliest_task_created_at: Option<String>,
}

/// One finalized [`ExecutionReceipt`] paired with the [`Estimate`] its
/// originating plan was actually made from — the sample set
/// `libra-governor-estimator::calibration` computes duration coverage and
/// admission-replay metrics from. See
/// [`LedgerStore::calibration_pairs`].
#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationPair {
    pub estimate: Estimate,
    pub actual_duration_secs: u64,
    /// The features the finalized receipt carried (HORO-1130), if any —
    /// `None` for a pre-MVP-2 receipt. Kept alongside the estimate so a
    /// caller can stratify by task class without a second query.
    pub task_features: Option<TaskFeatures>,
    pub recorded_at: OffsetDateTime,
    /// The execution regime the finalized receipt carried (HORO-1671),
    /// if any — `None` for a pre-HORO-1671 receipt.
    pub regime: Option<RegimeProvenance>,
}

#[cfg(test)]
mod calibration_pairs_tests {
    use super::*;
    use libra_governor_domain::{BucketTier, CompletionCriterion, Confidence, TaskIdentity};

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    fn computed_estimate() -> Estimate {
        Estimate {
            duration_p50_secs: Some(30),
            duration_p80_secs: Some(50),
            duration_p90_secs: Some(60),
            resource_p50: None,
            resource_p80: None,
            resource_p90: None,
            confidence: Confidence::Medium,
            sample_count: 8,
            cold_start: false,
            estimator_version: "v3-tiered-confidence".to_string(),
            reason: None,
            feature_schema_version: "fs-v1".to_string(),
            bucket_tier: BucketTier::Global,
            regime: Default::default(),
        }
    }

    /// Inserts one full task -> contract -> plan -> receipt trajectory so
    /// a `calibration_pairs()` row exists for it. `estimate` is attached
    /// to the plan verbatim (`None` simulates a pre-HORO-1126 plan).
    fn seed_receipt(store: &mut LedgerStore, estimate: Option<Estimate>, actual_secs: u64) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, now()).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, now())
            .unwrap();

        let mut plan = ExecutionPlan::new(identity.id, contract.revision, None, now());
        if let Some(estimate) = estimate {
            plan = plan.with_estimate(estimate);
        }
        store.insert_plan(&plan).unwrap();

        let receipt = ExecutionReceipt::new(
            identity.id,
            contract.revision,
            plan.id,
            actual_secs,
            vec![],
            ExecutionOutcome::Unknown,
            now(),
        );
        store.insert_receipt(&receipt).unwrap();
    }

    #[test]
    fn excludes_receipts_whose_plan_has_no_estimate_at_all() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_receipt(&mut store, None, 42);

        let (pairs, dropped) = store.calibration_pairs().unwrap();
        assert!(pairs.is_empty());
        assert_eq!(dropped, 1);
    }

    #[test]
    fn excludes_cold_start_estimates() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_receipt(&mut store, Some(Estimate::cold_start()), 42);

        let (pairs, dropped) = store.calibration_pairs().unwrap();
        assert!(pairs.is_empty());
        assert_eq!(dropped, 1);
    }

    #[test]
    fn keeps_a_real_computed_estimate_paired_with_its_actual() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_receipt(&mut store, Some(computed_estimate()), 55);

        let (pairs, dropped) = store.calibration_pairs().unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].actual_duration_secs, 55);
        assert_eq!(pairs[0].estimate.duration_p90_secs, Some(60));
        assert!(!pairs[0].estimate.cold_start);
    }

    #[test]
    fn a_mix_of_rows_keeps_only_the_eligible_ones() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_receipt(&mut store, Some(computed_estimate()), 10);
        seed_receipt(&mut store, Some(computed_estimate()), 20);
        seed_receipt(&mut store, Some(Estimate::cold_start()), 30);
        seed_receipt(&mut store, None, 40);

        let (pairs, dropped) = store.calibration_pairs().unwrap();
        assert_eq!(pairs.len(), 2);
        assert_eq!(dropped, 2);
    }
}

#[cfg(test)]
mod evidence_aggregates_tests {
    use super::*;
    use libra_governor_domain::{
        BucketTier, CompletionCriterion, Confidence, DenyReason, ReplanTriggerKind, TaskIdentity,
    };

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    /// Seeds one task with a contract and a preflight plan carrying the
    /// given admission (or none), returning the task id and plan.
    fn seed_preflight(store: &mut LedgerStore, admission: Option<Admission>) -> (TaskId, PlanId) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, now()).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, now())
            .unwrap();
        let mut plan = ExecutionPlan::new(identity.id, contract.revision, None, now());
        if let Some(admission) = admission {
            plan = plan.with_admission(admission);
        }
        let plan_id = plan.id;
        store.insert_plan(&plan).unwrap();
        (identity.id, plan_id)
    }

    #[test]
    fn an_empty_ledger_reports_all_zero_counts_and_no_earliest_task() {
        let store = LedgerStore::open_in_memory().unwrap();
        let agg = store.evidence_aggregates().unwrap();
        assert_eq!(agg, EvidenceAggregates::default());
    }

    #[test]
    fn aggregates_reflect_real_seeded_state_exactly() {
        let mut store = LedgerStore::open_in_memory().unwrap();

        // Two admitted preflights, one denied, one with no admission
        // recorded at all.
        seed_preflight(&mut store, Some(Admission::Admit));
        let (task_id, plan_id) = seed_preflight(&mut store, Some(Admission::Admit));
        seed_preflight(
            &mut store,
            Some(Admission::Deny(vec![
                DenyReason::ConfidenceBelowThreshold {
                    actual: Confidence::Low,
                    required: Confidence::Medium,
                },
            ])),
        );
        seed_preflight(&mut store, None);

        // One replan against the second admitted task.
        let reason = ReplanReason::new(ReplanTriggerKind::ToolCallCountExceeded, "test replan");
        let remaining = libra_governor_domain::RemainingEstimate::from_bucketed(Estimate {
            duration_p50_secs: Some(30),
            duration_p80_secs: Some(50),
            duration_p90_secs: Some(60),
            resource_p50: None,
            resource_p80: None,
            resource_p90: None,
            confidence: Confidence::Medium,
            sample_count: 8,
            cold_start: false,
            estimator_version: "v3-tiered-confidence".to_string(),
            reason: None,
            feature_schema_version: "fs-v1".to_string(),
            bucket_tier: BucketTier::Global,
            regime: Default::default(),
        });
        let new_plan = ExecutionPlan::new(task_id, 1, None, now())
            .with_replan_linkage(plan_id, reason.clone());
        store.insert_plan(&new_plan).unwrap();
        let record = ReplanRecord {
            id: ReplanId::new(),
            task_id,
            prior_plan_id: plan_id,
            new_plan_id: new_plan.id,
            reason,
            remaining_estimate: remaining,
            created_at: now(),
        };
        store.insert_replan_event(&record).unwrap();

        // One finalized receipt for that same task.
        let receipt = ExecutionReceipt::new(
            task_id,
            1,
            new_plan.id,
            120,
            vec![],
            ExecutionOutcome::Unknown,
            now(),
        );
        store.insert_receipt(&receipt).unwrap();

        let agg = store.evidence_aggregates().unwrap();
        assert_eq!(agg.task_count, 4);
        assert_eq!(agg.preflight_count, 4);
        assert_eq!(agg.replan_count, 1);
        assert_eq!(agg.completed_task_count, 1);
        assert_eq!(agg.completed_execution_count, 1);
        assert_eq!(agg.admission_admit_count, 2);
        assert_eq!(agg.admission_deny_count, 1);
        assert_eq!(agg.admission_approval_required_count, 0);
        assert_eq!(agg.admission_unrecorded_count, 1);
        assert!(agg.earliest_task_created_at.is_some());
    }
}

#[cfg(test)]
mod replan_persistence_tests {
    use super::*;
    use libra_governor_domain::{
        CompletionCriterion, Confidence, RemainingEstimate, ReplanTriggerKind, TaskIdentity,
    };

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    fn seed_plan(store: &mut LedgerStore) -> (TaskId, ExecutionPlan) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, now()).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, now())
            .unwrap();
        let plan = ExecutionPlan::new(identity.id, contract.revision, None, now());
        store.insert_plan(&plan).unwrap();
        (identity.id, plan)
    }

    fn sample_remaining_estimate() -> RemainingEstimate {
        RemainingEstimate::from_bucketed(Estimate {
            duration_p50_secs: Some(30),
            duration_p80_secs: Some(50),
            duration_p90_secs: Some(60),
            resource_p50: None,
            resource_p80: None,
            resource_p90: None,
            confidence: Confidence::Medium,
            sample_count: 8,
            cold_start: false,
            estimator_version: "v3-tiered-confidence".to_string(),
            reason: None,
            feature_schema_version: "fs-v1".to_string(),
            bucket_tier: libra_governor_domain::BucketTier::Global,
            regime: Default::default(),
        })
    }

    #[test]
    fn a_replanned_plan_persists_its_linkage_and_round_trips() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, prior) = seed_plan(&mut store);

        let reason = ReplanReason::new(
            ReplanTriggerKind::ToolCallCountExceeded,
            "n=17 vs typical 6",
        );
        let new_plan = ExecutionPlan::new(task_id, prior.contract_revision, None, now())
            .with_estimate(sample_remaining_estimate().estimate.clone())
            .with_replan_linkage(prior.id, reason.clone());
        store.insert_plan(&new_plan).unwrap();

        let fetched = store.get_plan(new_plan.id).unwrap().expect("plan exists");
        assert_eq!(fetched.replaces, Some(prior.id));
        assert_eq!(fetched.replan_reason, Some(reason));
    }

    #[test]
    fn an_original_plan_carries_no_replan_linkage_after_round_tripping() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (_task_id, plan) = seed_plan(&mut store);

        let fetched = store.get_plan(plan.id).unwrap().expect("plan exists");
        assert_eq!(fetched.replaces, None);
        assert_eq!(fetched.replan_reason, None);
    }

    #[test]
    fn replan_history_for_task_is_empty_before_any_replan() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, _plan) = seed_plan(&mut store);
        assert_eq!(store.replan_history_for_task(task_id).unwrap(), vec![]);
    }

    #[test]
    fn replan_history_for_task_is_queryable_after_a_replan_event() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, prior) = seed_plan(&mut store);

        let reason = ReplanReason::new(ReplanTriggerKind::PossibleToolLoop, "4x Bash in a row");
        let new_plan = ExecutionPlan::new(task_id, prior.contract_revision, None, now())
            .with_replan_linkage(prior.id, reason.clone());
        store.insert_plan(&new_plan).unwrap();

        let record = libra_governor_domain::ReplanRecord {
            id: libra_governor_domain::ReplanId::new(),
            task_id,
            prior_plan_id: prior.id,
            new_plan_id: new_plan.id,
            reason: reason.clone(),
            remaining_estimate: sample_remaining_estimate(),
            created_at: now(),
        };
        store.insert_replan_event(&record).unwrap();

        let history = store.replan_history_for_task(task_id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].prior_plan_id, prior.id);
        assert_eq!(history[0].new_plan_id, new_plan.id);
        assert_eq!(
            history[0].reason.trigger,
            ReplanTriggerKind::PossibleToolLoop
        );
        assert_eq!(history[0].reason.detail, reason.detail);
    }
}

/// HORO-1723: which row a work duration is measured from.
///
/// Every timestamp in this module is an explicit offset from a fixed
/// base, never the wall clock. The defect being guarded against is a
/// duration anchored to the wrong row, and under a live clock every row
/// in a test is the same age — so a test that let the clock supply the
/// timestamps could not tell the right anchor from any other one. That
/// is exactly why the original bug survived a green suite.
#[cfg(test)]
mod plan_lineage_tests {
    use super::*;
    use libra_governor_domain::{
        CompletionCriterion, ReplanReason, ReplanTriggerKind, TaskIdentity,
    };
    use time::Duration;

    fn at(hours: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + Duration::hours(hours)
    }

    fn seed_task(
        store: &mut LedgerStore,
        created_at: OffsetDateTime,
    ) -> (TaskId, CompletionContract) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, created_at).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, created_at)
            .unwrap();
        (identity.id, contract)
    }

    /// Inserts a plan that starts a fresh lineage (`replaces` is `None`),
    /// which is the shape every new prompt produces.
    fn plan(
        store: &mut LedgerStore,
        task_id: TaskId,
        contract: &CompletionContract,
        created_at: OffsetDateTime,
    ) -> ExecutionPlan {
        let plan = ExecutionPlan::new(task_id, contract.revision, None, created_at);
        store.insert_plan(&plan).unwrap();
        plan
    }

    /// Inserts a plan that supersedes `prior`, the shape the daemon's
    /// replan path writes.
    fn replan_of(
        store: &mut LedgerStore,
        task_id: TaskId,
        contract: &CompletionContract,
        prior: &ExecutionPlan,
        created_at: OffsetDateTime,
    ) -> ExecutionPlan {
        let plan = ExecutionPlan::new(task_id, contract.revision, None, created_at)
            .with_replan_linkage(
                prior.id,
                ReplanReason::new(ReplanTriggerKind::ToolCallCountExceeded, "seeded"),
            );
        store.insert_plan(&plan).unwrap();
        plan
    }

    #[test]
    fn an_unreplanned_plan_anchors_to_its_own_creation() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));
        // The task is 100 hours older than the plan. An anchor that read
        // the task — or the session, which is what HORO-1723 actually
        // did — would return `at(0)` here.
        let only = plan(&mut store, task_id, &contract, at(100));

        assert_eq!(
            store.plan_lineage_started_at(only.id).unwrap(),
            Some(at(100))
        );
    }

    #[test]
    fn a_replanned_plan_anchors_to_the_turns_start_not_to_the_replan() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));
        let root = plan(&mut store, task_id, &contract, at(100));
        let replacement = replan_of(&mut store, task_id, &contract, &root, at(101));

        assert_eq!(
            store.plan_lineage_started_at(replacement.id).unwrap(),
            Some(at(100)),
            "the hour of work that preceded the replan is part of this turn; \
             anchoring to the replacement plan would silently discard it"
        );
    }

    #[test]
    fn a_chain_of_replans_walks_all_the_way_to_the_lineage_root() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));
        let root = plan(&mut store, task_id, &contract, at(100));
        let second = replan_of(&mut store, task_id, &contract, &root, at(101));
        let third = replan_of(&mut store, task_id, &contract, &second, at(102));
        let fourth = replan_of(&mut store, task_id, &contract, &third, at(103));

        assert_eq!(
            store.plan_lineage_started_at(fourth.id).unwrap(),
            Some(at(100)),
            "a single-hop walk would stop at the third plan and under-report by two hours"
        );
    }

    /// The property that stops HORO-1723 from reappearing in a different
    /// shape. Anchoring to the *session* made each successive turn report
    /// a longer duration than the last; anchoring to the lineage root
    /// gives each turn its own start, because only the replan path ever
    /// writes `replaces_plan_id`.
    #[test]
    fn a_later_turn_on_the_same_task_anchors_to_its_own_start() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));

        let first_turn_root = plan(&mut store, task_id, &contract, at(100));
        let first_turn_replan =
            replan_of(&mut store, task_id, &contract, &first_turn_root, at(101));
        // A second prompt, 99 hours of idle time later, on the same task.
        let second_turn = plan(&mut store, task_id, &contract, at(200));

        assert_eq!(
            store.plan_lineage_started_at(first_turn_replan.id).unwrap(),
            Some(at(100))
        );
        assert_eq!(
            store.plan_lineage_started_at(second_turn.id).unwrap(),
            Some(at(200)),
            "the second turn must not absorb the first turn's work or the idle time between them"
        );
    }

    #[test]
    fn an_unknown_plan_has_no_lineage_anchor() {
        let store = LedgerStore::open_in_memory().unwrap();
        assert_eq!(
            store.plan_lineage_started_at(PlanId::new()).unwrap(),
            None,
            "an absent plan must be reported as absent, so the caller chooses its own fallback"
        );
    }

    /// A lineage whose ancestor row is absent must degrade to an
    /// under-estimate rather than fail: `Finalize` runs inside the `Stop`
    /// hook, and an error there costs the operator the receipt entirely.
    ///
    /// The dangling link is created by inserting a plan that points at a
    /// `PlanId` which was never inserted, rather than by deleting the
    /// ancestor. `replaces_plan_id` carries no foreign key, so the two
    /// are equivalent to the walk — and the ledger crate deliberately
    /// contains no row-eviction statement at all, which is how
    /// `libra-governor-evidence-adapter`'s
    /// `dropped_count_zero_is_provable_no_eviction_path_exists_in_ledger`
    /// proves its `dropped_total` is a real zero. Writing a `DELETE` here
    /// would break that proof to make this test more convenient.
    #[test]
    fn a_lineage_whose_ancestor_row_is_absent_degrades_to_the_deepest_survivor() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));

        let orphan = ExecutionPlan::new(task_id, contract.revision, None, at(101))
            .with_replan_linkage(
                PlanId::new(),
                ReplanReason::new(ReplanTriggerKind::ToolCallCountExceeded, "ancestor absent"),
            );
        store.insert_plan(&orphan).unwrap();

        assert_eq!(
            store.plan_lineage_started_at(orphan.id).unwrap(),
            Some(at(101)),
            "a dangling replaces_plan_id must resolve to the deepest plan still present, \
             not error and not report absence"
        );
    }

    /// `replaces_plan_id` is a plain `TEXT` column with no foreign key —
    /// SQLite cannot add one via `ALTER TABLE` — so a cycle is reachable
    /// through corruption, and an unbounded recursive walk would spin
    /// inside SQLite and wedge the `Stop` hook rather than fail.
    #[test]
    fn a_cyclic_replaces_link_terminates_rather_than_spinning() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        let (task_id, contract) = seed_task(&mut store, at(0));
        let first = plan(&mut store, task_id, &contract, at(100));
        let second = replan_of(&mut store, task_id, &contract, &first, at(101));
        store
            .conn
            .execute(
                "UPDATE plans SET replaces_plan_id = ?1 WHERE id = ?2",
                [second.id.0.to_string(), first.id.0.to_string()],
            )
            .unwrap();

        let anchor = store
            .plan_lineage_started_at(second.id)
            .expect("a cyclic lineage must not error")
            .expect("a cyclic lineage must still yield a timestamp");
        assert!(
            anchor == at(100) || anchor == at(101),
            "the bounded walk must return one of the two plans in the cycle, got {anchor}"
        );
    }
}

#[cfg(test)]
mod usage_basis_tests {
    use super::*;
    use libra_governor_domain::{CompletionCriterion, ResourceAmount, TaskIdentity};

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    /// Records one receipt with `usage` and `secs` duration. When
    /// `legacy` is true the row is rewritten to the pre-0019 shape
    /// (`usage_basis` NULL), as a receipt written before the marker existed.
    fn seed_usage_receipt(
        store: &mut LedgerStore,
        usage: Vec<ResourceAmount>,
        secs: u64,
        legacy: bool,
    ) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, now()).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, now())
            .unwrap();
        let plan = ExecutionPlan::new(identity.id, contract.revision, None, now());
        store.insert_plan(&plan).unwrap();
        let receipt = ExecutionReceipt::new(
            identity.id,
            contract.revision,
            plan.id,
            secs,
            usage,
            ExecutionOutcome::Unknown,
            now(),
        );
        store.insert_receipt(&receipt).unwrap();
        if legacy {
            store
                .conn
                .execute("UPDATE receipts SET usage_basis = NULL", [])
                .unwrap();
        }
    }

    #[test]
    fn a_marked_receipt_keeps_its_usage_for_calibration() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_usage_receipt(&mut store, vec![ResourceAmount::Tokens(500)], 30, false);

        let history = store.receipts_for_estimation("").unwrap();

        assert_eq!(history.len(), 1);
        assert_eq!(history[0].1.actual_usage, vec![ResourceAmount::Tokens(500)]);
    }

    #[test]
    fn an_unmarked_receipt_withholds_usage_but_keeps_duration() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_usage_receipt(
            &mut store,
            vec![ResourceAmount::Tokens(1_000_000)],
            90,
            true,
        );

        let history = store.receipts_for_estimation("").unwrap();

        assert_eq!(history.len(), 1);
        assert!(history[0].1.actual_usage.is_empty());
        assert_eq!(history[0].1.actual_duration_secs, 90);
    }

    #[test]
    fn a_receipt_with_an_unknown_basis_withholds_usage_too() {
        let mut store = LedgerStore::open_in_memory().unwrap();
        seed_usage_receipt(&mut store, vec![ResourceAmount::Tokens(700)], 45, false);
        store
            .conn
            .execute("UPDATE receipts SET usage_basis = 'other_v2'", [])
            .unwrap();

        let history = store.receipts_for_estimation("").unwrap();

        assert_eq!(history.len(), 1);
        assert!(history[0].1.actual_usage.is_empty());
        assert_eq!(history[0].1.actual_duration_secs, 45);
    }
}

#[cfg(test)]
mod estimation_window_tests {
    use super::*;
    use crate::{ESTIMATION_HISTORY_WINDOW as GLOBAL, ESTIMATION_REPO_HISTORY_WINDOW as REPO};
    use libra_governor_domain::{BuildTopology, ExecutionOutcome};
    use time::format_description::well_known::Rfc3339;
    use time::Duration;

    fn minute(m: i64) -> String {
        (OffsetDateTime::UNIX_EPOCH + Duration::minutes(m))
            .format(&Rfc3339)
            .unwrap()
    }

    fn features_json(repo_key: &str) -> String {
        serde_json::to_string(&TaskFeatures {
            repo_key: repo_key.to_string(),
            topology: BuildTopology::Cargo,
            model: None,
            prompt_char_len: 10,
            prompt_line_count: 1,
            prompt_code_block_count: 0,
            prompt_has_traceback: false,
            prompt_filepath_token_count: 0,
            prompt_numeric_token_count: 0,
            likely_affected_path_count: 0,
            detected_test_command_count: 0,
            feature_schema_version: "test".to_string(),
        })
        .unwrap()
    }

    /// Inserts one minimal receipt straight into the table (foreign keys off: these tests
    /// exercise the read, not the plan bookkeeping). `calls` is the receipt's identity in every
    /// assertion below; `features` is the raw `task_features_json` column value.
    fn raw_receipt(store: &LedgerStore, recorded_at: &str, calls: i64, features: Option<&str>) {
        store.conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                        actual_usage_json, outcome_json, recorded_at,
                                        tool_call_count, task_features_json)
                 VALUES (?1, ?2, 1, 5, '[]', ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    Uuid::new_v4().to_string(),
                    Uuid::new_v4().to_string(),
                    serde_json::to_string(&ExecutionOutcome::Unknown).unwrap(),
                    recorded_at,
                    calls,
                    features,
                ],
            )
            .unwrap();
    }

    fn in_repo(store: &LedgerStore, m: i64, calls: i64, repo: &str) {
        raw_receipt(store, &minute(m), calls, Some(&features_json(repo)));
    }

    fn calls(history: &[(Option<TaskFeatures>, ExecutionReceipt)]) -> Vec<u64> {
        history.iter().map(|(_, r)| r.tool_call_count).collect()
    }

    /// `rare` has 30 old receipts; `busy` has more than the global window of newer ones.
    fn rare_and_busy() -> LedgerStore {
        let store = LedgerStore::open_in_memory().unwrap();
        // The pragma is a no-op inside a transaction, so it must come first.
        store.conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        store.conn.execute_batch("BEGIN").unwrap();
        for i in 0..30 {
            in_repo(&store, i, i, "rare");
        }
        for i in 0..(GLOBAL as i64 + 5) {
            in_repo(&store, 1_000 + i, 1_000 + i, "busy");
        }
        store.conn.execute_batch("COMMIT").unwrap();
        store
    }

    #[test]
    fn the_global_window_is_the_newest_receipts_by_recorded_at_oldest_first() {
        let store = LedgerStore::open_in_memory().unwrap();
        // Inserted out of time order: the newest is not the last row inserted.
        for m in [5, 2, 9, 0, 7, 11, 3, 10, 1, 8, 6, 4] {
            raw_receipt(&store, &minute(m), m, None);
        }

        let history = store.receipts_for_estimation_scoped(5, None).unwrap();

        assert_eq!(calls(&history), vec![7, 8, 9, 10, 11]);
    }

    #[test]
    fn receipts_recorded_at_the_same_instant_are_cut_by_insertion_order() {
        let store = LedgerStore::open_in_memory().unwrap();
        for i in 0..8 {
            raw_receipt(&store, &minute(1), i, None);
        }

        let first = store.receipts_for_estimation_scoped(3, None).unwrap();
        let second = store.receipts_for_estimation_scoped(3, None).unwrap();

        assert_eq!(calls(&first), vec![5, 6, 7], "the last three inserted");
        assert_eq!(
            calls(&first),
            calls(&second),
            "the same ledger, the same set"
        );
    }

    #[test]
    fn a_window_larger_than_the_history_returns_everything() {
        let store = LedgerStore::open_in_memory().unwrap();
        for m in 0..4 {
            raw_receipt(&store, &minute(m), m, None);
        }

        assert_eq!(
            calls(
                &store
                    .receipts_for_estimation_scoped(usize::MAX, None)
                    .unwrap()
            ),
            vec![0, 1, 2, 3]
        );
        assert!(LedgerStore::open_in_memory()
            .unwrap()
            .receipts_for_estimation_scoped(5, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_receipt_in_both_windows_appears_once() {
        let store = LedgerStore::open_in_memory().unwrap();
        for i in 0..(GLOBAL as i64 + 10) {
            in_repo(&store, i, i, "only");
        }

        let history = store.receipts_for_estimation("only").unwrap();

        // The repo window is a subset of the global window here, so the union is the global one.
        assert_eq!(history.len(), GLOBAL);
        assert_eq!(history[0].1.tool_call_count, 10, "oldest 10 dropped");
        let ids: std::collections::HashSet<_> = history.iter().map(|(_, r)| r.plan_id).collect();
        assert_eq!(ids.len(), history.len(), "no receipt twice");
    }

    #[test]
    fn a_rarely_used_repository_keeps_its_old_receipts_and_others_do_not_see_them() {
        let store = rare_and_busy();

        let rare = store.receipts_for_estimation("rare").unwrap();
        let busy = store.receipts_for_estimation("busy").unwrap();
        let unknown = store.receipts_for_estimation("never-seen").unwrap();

        let rare_own = rare
            .iter()
            .filter(|(f, _)| f.as_ref().is_some_and(|f| f.repo_key == "rare"))
            .count();
        assert_eq!(
            rare_own, 30,
            "all of the rare repository's receipts survive"
        );
        assert_eq!(rare.len(), GLOBAL + 30, "the global window plus its own");
        assert!(rare.len() <= GLOBAL + REPO, "the documented bound");
        assert!(
            busy.iter()
                .all(|(f, _)| f.as_ref().unwrap().repo_key == "busy"),
            "another repository's old receipts are not pulled in"
        );
        assert_eq!(busy.len(), GLOBAL);
        assert_eq!(
            unknown.len(),
            GLOBAL,
            "an unseen repository gets only the global window"
        );
    }

    #[test]
    fn the_merged_window_is_oldest_first_with_a_stable_order() {
        let store = rare_and_busy();

        let first = store.receipts_for_estimation("rare").unwrap();
        let second = store.receipts_for_estimation("rare").unwrap();

        let key = |h: &[(Option<TaskFeatures>, ExecutionReceipt)]| -> Vec<_> {
            h.iter()
                .map(|(_, r)| (r.recorded_at, r.tool_call_count))
                .collect()
        };
        assert_eq!(key(&first), key(&second), "deterministic");
        let times: Vec<_> = first.iter().map(|(_, r)| r.recorded_at).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]), "oldest first");
    }

    #[test]
    fn the_narrow_read_matches_the_full_read_in_every_scope() {
        let store = rare_and_busy();
        // The newest receipt, so it is inside the global window; it carries no features.
        raw_receipt(&store, &minute(5_000), 99, None);

        for repo in ["rare", "busy", "never-seen"] {
            let full = store.receipts_for_estimation(repo).unwrap();
            let narrow = store.tool_call_history_for_estimation(repo).unwrap();
            assert_eq!(
                narrow,
                full.iter()
                    .map(|(f, r)| (f.clone(), r.tool_call_count))
                    .collect::<Vec<_>>(),
                "diverged for {repo}"
            );
        }
        let narrow = store.tool_call_history_for_estimation("rare").unwrap();
        assert!(
            narrow.iter().any(|(f, _)| f.is_none()),
            "no-features receipt kept"
        );
    }

    #[test]
    fn reading_the_windows_never_deletes_or_rewrites_a_receipt() {
        let store = rare_and_busy();
        let snapshot = |store: &LedgerStore| -> Vec<String> {
            let mut stmt = store
                .conn
                .prepare("SELECT * FROM receipts ORDER BY rowid")
                .unwrap();
            let columns = stmt.column_count();
            stmt.query_map([], |row| {
                let mut line = String::new();
                for c in 0..columns {
                    line.push_str(&format!("{:?}|", row.get::<_, rusqlite::types::Value>(c)?));
                }
                Ok(line)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        };
        let before = snapshot(&store);

        store
            .receipts_for_estimation_scoped(5, Some(("rare", 3)))
            .unwrap();
        store.receipts_for_estimation("rare").unwrap();
        store.tool_call_history_for_estimation("busy").unwrap();

        assert_eq!(before.len(), 30 + GLOBAL + 5);
        assert_eq!(snapshot(&store), before);
    }

    #[test]
    fn an_empty_features_value_neither_breaks_the_repo_read_nor_matches_a_repository() {
        let store = LedgerStore::open_in_memory().unwrap();
        raw_receipt(&store, &minute(1), 1, Some(""));
        raw_receipt(&store, &minute(2), 2, Some("   "));
        in_repo(&store, 3, 3, "repo-a");

        let history = store.receipts_for_estimation("repo-a").unwrap();
        let narrow = store.tool_call_history_for_estimation("repo-a").unwrap();

        assert_eq!(calls(&history), vec![1, 2, 3]);
        assert_eq!(narrow.len(), 3);
        // Through the repository window alone only the real repo-a receipt is selected.
        let repo_only = store
            .receipts_for_estimation_scoped(0, Some(("repo-a", 10)))
            .unwrap();
        assert_eq!(calls(&repo_only), vec![3]);
    }

    #[test]
    fn each_bounded_read_uses_its_index_and_no_temp_sort() {
        let store = LedgerStore::open_in_memory().unwrap();
        let cases: [(&str, bool, &str); 4] = [
            (RECEIPTS_GLOBAL_SQL, false, "idx_receipts_recorded_at"),
            (TOOL_CALLS_GLOBAL_SQL, false, "idx_receipts_recorded_at"),
            (RECEIPTS_REPO_SQL, true, "idx_receipts_repo_recorded_at"),
            (TOOL_CALLS_REPO_SQL, true, "idx_receipts_repo_recorded_at"),
        ];
        for (sql, takes_repo, index) in cases {
            let mut stmt = store
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let args: Vec<rusqlite::types::Value> = if takes_repo {
                vec![10_i64.into(), "repo-a".to_string().into()]
            } else {
                vec![10_i64.into()]
            };
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(args), |row| {
                    row.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let plan = plan.join(" / ");
            assert!(plan.contains(index), "expected {index}, got: {plan}");
            assert!(
                !plan.contains("TEMP B-TREE"),
                "a full sort would be back: {plan}"
            );
        }
    }
}
