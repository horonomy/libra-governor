//! Read-only task rows for the local dashboard (HORO-2822, ADR-0028 D1).
//!
//! This is a plain reader over existing tables (`tasks`, `plans`,
//! `receipts`, `outcome_attestations`). It adds no column, no table and no
//! write path, and it returns raw stored text (JSON blobs, timestamps) so the
//! caller decides what is shown; nothing here can carry prompt, source or
//! tool-output content because those columns do not exist (see crate docs).

use rusqlite::{params, OptionalExtension};

use crate::{extension::authoritative_terminal_kinds, store::LedgerStore, LedgerError};

/// Which tasks to read. Newest first by `(created_at, task_id)`.
#[derive(Debug, Clone, Default)]
pub struct DashboardTaskFilter {
    /// Maximum rows returned.
    pub limit: u32,
    /// Keyset cursor: only rows strictly older than `(created_at, task_id)`.
    pub before: Option<(String, String)>,
    /// `created_at >= since` (RFC 3339 text comparison).
    pub since: Option<String>,
    /// `created_at < until`.
    pub until: Option<String>,
    /// Exactly this task.
    pub task_id: Option<String>,
}

/// The newest receipt of a task, as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardReceipt {
    pub recorded_at: String,
    pub actual_duration_secs: i64,
    pub actual_usage_json: String,
    /// `receipts.usage_basis`; usage without
    /// [`crate::USAGE_BASIS_FRESH_DEDUP_V1`] is not comparable.
    pub usage_basis: Option<String>,
    pub provider: Option<String>,
}

/// How a task's outcome was resolved from its attestations (ADR-0017).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutcomeState {
    /// Exactly one terminal outcome kind is authoritative for the latest
    /// receipt's contract revision.
    Attested,
    /// No authoritative terminal outcome exists for that revision (unverified
    /// claims, claims for another revision and unbound claims never count).
    #[default]
    Unattested,
    /// Authoritative attestations for that revision disagree. The outcome is
    /// unknown; nothing picks the most recent claim.
    Conflict,
}

/// Which authoritative source kind backs an attested outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeSourceKind {
    Provider,
    GovernorLocal,
}

/// Closed-vocabulary provenance of a task's resolved outcome. Local-dashboard
/// detail only; never part of the sync record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutcomeProvenance {
    pub state: OutcomeState,
    /// Present only when `state` is [`OutcomeState::Attested`].
    pub source: Option<OutcomeSourceKind>,
}

/// One task with the facts the dashboard needs, raw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashboardTaskRow {
    pub task_id: String,
    pub created_at: String,
    /// `estimate_json` of the task's newest plan that has one.
    pub plan_estimate_json: Option<String>,
    pub receipt: Option<DashboardReceipt>,
    /// The one terminal `outcome_kind` that is authoritative for the latest
    /// receipt's contract revision. `None` when unattested or in conflict.
    pub authoritative_outcome_kind: Option<String>,
    pub outcome_provenance: OutcomeProvenance,
}

/// Resolve a task's outcome exactly as `record_outcome_attestation` promotes
/// receipts: scoped to one contract revision, a disagreement is a conflict,
/// never "most recent wins".
fn resolve_outcome(
    conn: &rusqlite::Connection,
    task_id: &str,
    revision: Option<u32>,
) -> Result<(Option<String>, OutcomeProvenance), LedgerError> {
    let Some(revision) = revision else {
        return Ok((None, OutcomeProvenance::default()));
    };
    let mut kinds = authoritative_terminal_kinds(conn, task_id, revision)?;
    if kinds.len() > 1 {
        return Ok((
            None,
            OutcomeProvenance {
                state: OutcomeState::Conflict,
                source: None,
            },
        ));
    }
    let Some(kind) = kinds.pop() else {
        return Ok((None, OutcomeProvenance::default()));
    };
    let source: Option<String> = conn
        .query_row(
            "SELECT source FROM outcome_attestations
             WHERE task_id = ?1 AND contract_revision = ?2 AND authoritative = 1
               AND outcome_kind = ?3
             ORDER BY attested_at DESC, rowid DESC LIMIT 1",
            params![task_id, revision, kind],
            |r| r.get(0),
        )
        .optional()?;
    let source = match source.as_deref() {
        Some("provider") => Some(OutcomeSourceKind::Provider),
        Some("governor_local") => Some(OutcomeSourceKind::GovernorLocal),
        _ => None,
    };
    Ok((
        Some(kind),
        OutcomeProvenance {
            state: OutcomeState::Attested,
            source,
        },
    ))
}

impl LedgerStore {
    /// Read task rows for the dashboard. Never writes.
    pub fn dashboard_task_rows(
        &self,
        filter: &DashboardTaskFilter,
    ) -> Result<Vec<DashboardTaskRow>, LedgerError> {
        Self::task_rows_on(&self.conn, filter)
    }

    /// The same read through any connection, so a caller already inside a
    /// ledger transaction reads its own uncommitted writes.
    pub(crate) fn task_rows_on(
        conn: &rusqlite::Connection,
        filter: &DashboardTaskFilter,
    ) -> Result<Vec<DashboardTaskRow>, LedgerError> {
        let (before_created, before_id) = match &filter.before {
            Some((c, i)) => (Some(c.as_str()), Some(i.as_str())),
            None => (None, None),
        };
        let mut stmt = conn.prepare(
            "SELECT task_id, created_at FROM tasks
             WHERE (?1 IS NULL OR created_at >= ?1)
               AND (?2 IS NULL OR created_at < ?2)
               AND (?3 IS NULL OR task_id = ?3)
               AND (?4 IS NULL OR created_at < ?4 OR (created_at = ?4 AND task_id < ?5))
             ORDER BY created_at DESC, task_id DESC
             LIMIT ?6",
        )?;
        let heads = stmt
            .query_map(
                params![
                    filter.since,
                    filter.until,
                    filter.task_id,
                    before_created,
                    before_id,
                    i64::from(filter.limit)
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let mut rows = Vec::with_capacity(heads.len());
        for (task_id, created_at) in heads {
            let plan_estimate_json: Option<String> = conn
                .query_row(
                    "SELECT estimate_json FROM plans
                     WHERE task_id = ?1 AND estimate_json IS NOT NULL
                     ORDER BY created_at DESC LIMIT 1",
                    params![task_id],
                    |r| r.get(0),
                )
                .optional()?;
            let latest_receipt = conn
                .query_row(
                    "SELECT recorded_at, actual_duration_secs, actual_usage_json,
                            usage_basis, provider, contract_revision
                     FROM receipts WHERE task_id = ?1
                     ORDER BY recorded_at DESC LIMIT 1",
                    params![task_id],
                    |r| {
                        Ok((
                            DashboardReceipt {
                                recorded_at: r.get(0)?,
                                actual_duration_secs: r.get(1)?,
                                actual_usage_json: r.get(2)?,
                                usage_basis: r.get(3)?,
                                provider: r.get(4)?,
                            },
                            r.get::<_, u32>(5)?,
                        ))
                    },
                )
                .optional()?;
            let (receipt, revision) = match latest_receipt {
                Some((receipt, revision)) => (Some(receipt), Some(revision)),
                None => (None, None),
            };
            let (authoritative_outcome_kind, outcome_provenance) =
                resolve_outcome(conn, &task_id, revision)?;
            rows.push(DashboardTaskRow {
                task_id,
                created_at,
                plan_estimate_json,
                receipt,
                authoritative_outcome_kind,
                outcome_provenance,
            });
        }
        Ok(rows)
    }

    /// Latest ledger write time across tasks, receipts and events, as stored.
    /// `None` for an empty ledger. Used only to report freshness.
    pub fn dashboard_last_activity(&self) -> Result<Option<String>, LedgerError> {
        Ok(self.conn.query_row(
            "SELECT MAX(t) FROM (
                SELECT MAX(created_at) AS t FROM tasks
                UNION ALL SELECT MAX(last_event_at) FROM tasks
                UNION ALL SELECT MAX(recorded_at) FROM receipts)",
            [],
            |r| r.get(0),
        )?)
    }
}
