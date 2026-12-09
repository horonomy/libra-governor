use libra_governor_domain::{
    Admission, CompletionContract, ExecutionEvent, ExecutionPlan, ExecutionReceipt, PlanId,
    ReplanRecord, TaskIdentity,
};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::{store::LedgerStore, transaction::begin, LedgerError};

fn rfc3339(t: time::OffsetDateTime) -> Result<String, LedgerError> {
    t.format(&Rfc3339)
        .map_err(|e| LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e))))
}

/// Env var read once per capture to stamp `dogfood_origin_profile`
/// (HORO-1376, ADR-0012 §3/§8). Any value other than the exact string
/// `"corporate"` is treated as `personal` — the safer default, since
/// `personal` is the profile with no destination-eligibility
/// consequences, whereas defaulting an ambiguous value to `corporate`
/// would risk *widening* what a later adapter treats as
/// permanently-corporate-scoped.
pub const DOGFOOD_PROFILE_ENV_VAR: &str = "LIBRA_GOVERNOR_DOGFOOD_PROFILE";

/// Reads [`DOGFOOD_PROFILE_ENV_VAR`], exact-matching only `"corporate"`;
/// everything else (unset, empty, misspelled) is `"personal"`.
fn dogfood_origin_profile() -> String {
    match std::env::var(DOGFOOD_PROFILE_ENV_VAR) {
        Ok(v) if v == "corporate" => "corporate".to_string(),
        _ => "personal".to_string(),
    }
}

impl LedgerStore {
    /// Inserts a new [`TaskIdentity`]. The durable anchor multiple
    /// sessions' events attach to via `task_id`.
    pub fn insert_task(
        &mut self,
        identity: &TaskIdentity,
        created_at: time::OffsetDateTime,
    ) -> Result<(), LedgerError> {
        let (ref_kind, ref_value) = match &identity.external_ref {
            Some(libra_governor_domain::ExternalRef::Jira(v)) => (Some("jira"), Some(v.clone())),
            Some(libra_governor_domain::ExternalRef::GitHub(v)) => {
                (Some("github"), Some(v.clone()))
            }
            Some(libra_governor_domain::ExternalRef::Other(v)) => (Some("other"), Some(v.clone())),
            None => (None, None),
        };

        self.conn.execute(
            "INSERT INTO tasks (task_id, external_ref_kind, external_ref_value, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                identity.id.to_string(),
                ref_kind,
                ref_value,
                rfc3339(created_at)?
            ],
        )?;
        Ok(())
    }

    /// Inserts a new contract revision (and its criteria) for a task, in a
    /// single transaction. Revisions are append-only: this never mutates
    /// an existing row.
    pub fn insert_contract(
        &mut self,
        task_id: libra_governor_domain::TaskId,
        contract: &CompletionContract,
        created_at: time::OffsetDateTime,
    ) -> Result<(), LedgerError> {
        let created_at = rfc3339(created_at)?;
        let tx = begin(&mut self.conn, rusqlite::TransactionBehavior::Deferred)?;
        tx.execute(
            "INSERT INTO contracts (task_id, revision, created_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![task_id.to_string(), contract.revision, created_at],
        )?;
        for (ordinal, criterion) in contract.criteria.iter().enumerate() {
            tx.execute(
                "INSERT INTO contract_criteria (task_id, revision, ordinal, description, required)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    task_id.to_string(),
                    contract.revision,
                    ordinal as i64,
                    criterion.description,
                    criterion.required,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Inserts an execution event and updates the owning task's
    /// `last_event_at` in the same transaction.
    ///
    /// `event_id` is the event's idempotency key: re-inserting the same
    /// `event_id` is a no-op (`INSERT OR IGNORE`), so a hook that retries
    /// after an ambiguous failure cannot double-count an event.
    pub fn insert_event(
        &mut self,
        event_id: Uuid,
        event: &ExecutionEvent,
    ) -> Result<(), LedgerError> {
        let occurred_at = rfc3339(event.occurred_at)?;
        let payload_json = serde_json::to_string(&event.kind).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;

        let tx = begin(&mut self.conn, rusqlite::TransactionBehavior::Deferred)?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO events (id, task_id, occurred_at, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                event_id.to_string(),
                event.task_id.to_string(),
                occurred_at,
                payload_json,
            ],
        )?;
        if inserted > 0 {
            tx.execute(
                "UPDATE tasks SET last_event_at = ?1 WHERE task_id = ?2",
                rusqlite::params![occurred_at, event.task_id.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Inserts an [`ExecutionPlan`], linking it to the task and the exact
    /// contract revision it assumed. `plan.estimate`, if present, is
    /// stored alongside so a later `Finalize` request can compare against
    /// the ORIGINAL estimate without re-running the estimator (HORO-1126).
    pub fn insert_plan(&mut self, plan: &ExecutionPlan) -> Result<(), LedgerError> {
        let estimate_json = plan
            .estimate
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let task_features_json = plan
            .task_features
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let replan_reason_json = plan
            .replan_reason
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let admission_json = plan
            .admission
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;

        let dogfood_event_id = Uuid::now_v7().to_string();
        let dogfood_origin_profile = dogfood_origin_profile();

        self.conn.execute(
            "INSERT INTO plans (id, task_id, contract_revision, recon_snapshot_ref, created_at, estimate_json, task_features_json, replaces_plan_id, replan_reason_json, admission_json, dogfood_event_id, dogfood_origin_profile)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                plan.id.0.to_string(),
                plan.task_id.to_string(),
                plan.contract_revision,
                plan.recon_snapshot_ref,
                rfc3339(plan.created_at)?,
                estimate_json,
                task_features_json,
                plan.replaces.map(|p| p.0.to_string()),
                replan_reason_json,
                admission_json,
                dogfood_event_id,
                dogfood_origin_profile,
            ],
        )?;

        // Stamped in a separate UPDATE, strictly after the row's own
        // durable INSERT above has already returned, so `dogfood_ingested_at`
        // is never equal-by-construction to `plan.created_at` (ADR-0012 §3).
        let ingested_at = rfc3339(time::OffsetDateTime::now_utc())?;
        self.conn.execute(
            "UPDATE plans SET dogfood_ingested_at = ?1 WHERE id = ?2",
            rusqlite::params![ingested_at, plan.id.0.to_string()],
        )?;
        Ok(())
    }

    /// Records the [`Admission`] verdict a plan's own preflight produced,
    /// after the fact (HORO-1146): `handle_preflight` inserts the plan
    /// before the admission decision is computed (the decision needs the
    /// task's budget, which itself needs the plan's own contract/estimate
    /// already committed), so the admission is written in this separate
    /// update rather than folded into `insert_plan`. A later
    /// material-event replan (`handle_tool_invoked`) reads this back via
    /// `get_plan` to decide whether the plan it is about to supersede was
    /// ever actually admitted.
    pub fn set_plan_admission(
        &mut self,
        plan_id: PlanId,
        admission: &Admission,
    ) -> Result<(), LedgerError> {
        let admission_json = serde_json::to_string(admission).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;
        self.conn.execute(
            "UPDATE plans SET admission_json = ?1 WHERE id = ?2",
            rusqlite::params![admission_json, plan_id.0.to_string()],
        )?;
        Ok(())
    }

    /// Inserts a [`ReplanRecord`] into the durable, queryable replan
    /// history (HORO-1139) — see `migrations/0005_replanning.sql`.
    pub fn insert_replan_event(&mut self, record: &ReplanRecord) -> Result<(), LedgerError> {
        let remaining_estimate_json =
            serde_json::to_string(&record.remaining_estimate).map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let trigger_json = serde_json::to_string(&record.reason.trigger).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;

        self.conn.execute(
            "INSERT INTO replan_events (id, task_id, prior_plan_id, new_plan_id, trigger, detail, remaining_estimate_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                record.id.0.to_string(),
                record.task_id.to_string(),
                record.prior_plan_id.0.to_string(),
                record.new_plan_id.0.to_string(),
                trigger_json,
                record.reason.detail,
                remaining_estimate_json,
                rfc3339(record.created_at)?,
            ],
        )?;
        Ok(())
    }

    /// Records that `task_id` just had an automatic replan at `now`, with
    /// the session's cumulative tool-call count at that moment
    /// (`tool_call_count_at_replan`): upserts `replan_state`,
    /// incrementing `auto_replan_count`, setting `last_replan_at`, and
    /// re-baselining `tool_call_count_at_last_replan` — the durable half
    /// of [`libra_governor_domain::ReplanHysteresisState`], surviving a
    /// daemon restart (a task, unlike a session, is expected to span
    /// more than one daemon process lifetime — see docs/adr/0002).
    ///
    /// The baseline re-set matters: without it, material-event detection
    /// would keep comparing against the session's raw cumulative
    /// tool-call count, which never goes back down after a replan —
    /// every subsequent tool call would look material again purely
    /// because the running total stays past the threshold. See
    /// [`libra_governor_domain::ReplanHysteresisState`] docs.
    pub fn record_replan_for_task(
        &mut self,
        task_id: libra_governor_domain::TaskId,
        now: time::OffsetDateTime,
        tool_call_count_at_replan: u64,
    ) -> Result<(), LedgerError> {
        self.conn.execute(
            "INSERT INTO replan_state (task_id, auto_replan_count, last_replan_at, tool_call_count_at_last_replan)
             VALUES (?1, 1, ?2, ?3)
             ON CONFLICT(task_id) DO UPDATE SET
                auto_replan_count = auto_replan_count + 1,
                last_replan_at = excluded.last_replan_at,
                tool_call_count_at_last_replan = excluded.tool_call_count_at_last_replan",
            rusqlite::params![
                task_id.to_string(),
                rfc3339(now)?,
                tool_call_count_at_replan as i64
            ],
        )?;
        Ok(())
    }

    /// Inserts an [`ExecutionReceipt`], the estimate-vs-actual record for
    /// one plan. A sync record queued for it carries the `unknown` guarantee;
    /// callers that know the running enforcement mode use
    /// [`Self::insert_receipt_with_sync_guarantee`].
    pub fn insert_receipt(&mut self, receipt: &ExecutionReceipt) -> Result<(), LedgerError> {
        self.insert_receipt_with_sync_guarantee(
            receipt,
            libra_governor_domain::sync_record::SyncGuarantee::Unknown,
        )
    }

    /// [`Self::insert_receipt`] with the guarantee label of the enforcement
    /// mode that was running when the receipt was written (ADR-0028 D5). The
    /// ledger records it as given and never decides or upgrades it.
    pub fn insert_receipt_with_sync_guarantee(
        &mut self,
        receipt: &ExecutionReceipt,
        sync_guarantee: libra_governor_domain::sync_record::SyncGuarantee,
    ) -> Result<(), LedgerError> {
        self.insert_receipt_with_sync_context(
            receipt,
            crate::SyncReceiptContext {
                guarantee: sync_guarantee,
                max_auto_replans: None,
            },
        )
    }

    /// [`Self::insert_receipt_with_sync_guarantee`] plus the replanning budget
    /// that was running, which the sync record's `replan.final_state` needs
    /// (ADR-0028 D10). Without it the replan block is recorded as unknown.
    pub fn insert_receipt_with_sync_context(
        &mut self,
        receipt: &ExecutionReceipt,
        sync: crate::SyncReceiptContext,
    ) -> Result<(), LedgerError> {
        let usage_json = serde_json::to_string(&receipt.actual_usage).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;
        let outcome_json = serde_json::to_string(&receipt.outcome).map_err(|e| {
            LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
        })?;
        let task_features_json = receipt
            .task_features
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let reservation_evidence_json = receipt
            .reservations
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        let regime_json = receipt
            .regime
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| {
                LedgerError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;

        let dogfood_event_id = Uuid::now_v7().to_string();
        let dogfood_origin_profile = dogfood_origin_profile();

        // One transaction for the receipt and, when the opt-in metadata sync
        // is active, its outbox row (ADR-0028 D6). Joins an enclosing
        // transaction as a savepoint.
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO receipts (task_id, plan_id, contract_revision, actual_duration_secs,
                                    actual_usage_json, outcome_json, recorded_at,
                                    tool_call_count, model, provider, task_features_json,
                                    reservation_evidence_json, dogfood_event_id, dogfood_origin_profile,
                                    regime_json, usage_basis)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            rusqlite::params![
                receipt.task_id.to_string(),
                receipt.plan_id.0.to_string(),
                receipt.contract_revision,
                receipt.actual_duration_secs as i64,
                usage_json,
                outcome_json,
                rfc3339(receipt.recorded_at)?,
                receipt.tool_call_count as i64,
                receipt.model,
                receipt.provider,
                task_features_json,
                reservation_evidence_json,
                dogfood_event_id,
                dogfood_origin_profile,
                regime_json,
                crate::USAGE_BASIS_FRESH_DEDUP_V1,
            ],
        )?;

        // See `insert_plan`'s identical rationale: `dogfood_ingested_at`
        // is stamped only after the receipt's own INSERT returns. Both
        // statements, and the sync outbox row, are in the one transaction
        // opened above, so they commit or roll back together.
        let ingested_at = rfc3339(time::OffsetDateTime::now_utc())?;
        tx.execute(
            "UPDATE receipts SET dogfood_ingested_at = ?1 WHERE task_id = ?2 AND plan_id = ?3",
            rusqlite::params![
                ingested_at,
                receipt.task_id.to_string(),
                receipt.plan_id.0.to_string()
            ],
        )?;
        crate::sync_outbox::after_receipt_recorded(&tx, &receipt.task_id.to_string(), sync);
        tx.commit()?;
        Ok(())
    }
}
