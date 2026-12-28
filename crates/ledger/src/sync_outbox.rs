//! Opt-in metadata-sync outbox (HORO-2902, ADR-0028 D6/D9).
//!
//! Default off: in state `not_enrolled` nothing is written anywhere. A row is
//! queued only in state `active` (enrolled and operator-approved), in the same
//! transaction that records the task's receipt, and never back-filled.
//!
//! Late outcome attestation (ADR-0028 D6, HORO-2904): the receipt is the close
//! event, but an authoritative outcome attested later that changes the task's
//! resolved outcome class queues a new revision from the same transaction that
//! records the attestation. The guarantee and replan budget passed in at
//! receipt time are persisted with the task's latest revision for that; a task
//! whose context was never recorded gets no revision and is counted in
//! `sync_gap`, never given a guessed context. Unverified attestations never
//! reach this path.
//!
//! Counting notes: `sync_gap` is incremented once per receipt while paused
//! (a second receipt for the same task counts again), and the row cap drops
//! only unleased rows, so leased rows can hold the outbox above the cap.
//!
//! Sync can never break the ledger write that triggers it: the enqueue runs in
//! its own savepoint, and a failure there rolls back only the enqueue and is
//! counted in the `sync_gap` loss counter.

use std::collections::BTreeMap;

use libra_governor_domain::sync_record::{
    self, SyncAdmission, SyncCoverage, SyncGuarantee, SyncRecordInputs, SyncReplan,
    SyncReplanByTrigger, SyncTaskRecordV1,
};
use libra_governor_domain::{Admission, ReplanTriggerKind};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::{task_facts_view, DashboardTaskFilter, LedgerError, LedgerStore};

/// What the writer of a receipt knows that the ledger cannot derive: the
/// guarantee label of the enforcement mode that was running (ADR-0028 D5) and
/// the automatic-replan budget in force (D10). Both are recorded as given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncReceiptContext {
    pub guarantee: SyncGuarantee,
    /// `ReplanHysteresisConfig::max_auto_replans` of the running daemon.
    /// `None` leaves the record's `replan` block unknown rather than assuming
    /// a budget.
    pub max_auto_replans: Option<u32>,
}

fn outcome_class_text(o: libra_governor_domain::gj3::OutcomeClass) -> &'static str {
    use libra_governor_domain::gj3::OutcomeClass;
    match o {
        OutcomeClass::Succeeded => "succeeded",
        OutcomeClass::Failed => "failed",
        OutcomeClass::Abandoned => "abandoned",
        OutcomeClass::Unattested => "unattested",
    }
}

fn guarantee_text(g: SyncGuarantee) -> Option<String> {
    serde_json::to_value(g)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
}

fn guarantee_from_text(text: &str) -> Option<SyncGuarantee> {
    serde_json::from_value(serde_json::Value::String(text.to_string())).ok()
}

/// Maximum queued rows. The ADR names a row cap but no value; on overflow the
/// oldest unleased rows are dropped and counted in `sync_gap`.
pub const SYNC_OUTBOX_ROW_CAP: i64 = 5_000;

/// Lifecycle of the opt-in sync (ADR-0028 D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncLifecycle {
    NotEnrolled,
    EnrolledUnapproved,
    Active,
    Disabled,
    PausedByOperator,
    PausedSchemaChange,
    /// Delivery paused by a response the client must not retry (D9 table).
    PausedDelivery,
}

impl SyncLifecycle {
    fn from_db(s: &str) -> Self {
        match s {
            "enrolled_unapproved" => Self::EnrolledUnapproved,
            "active" => Self::Active,
            "disabled" => Self::Disabled,
            "paused_by_operator" => Self::PausedByOperator,
            "paused_schema_change" => Self::PausedSchemaChange,
            "paused_delivery" => Self::PausedDelivery,
            _ => Self::NotEnrolled,
        }
    }

    /// The stored/exposed name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotEnrolled => "not_enrolled",
            Self::EnrolledUnapproved => "enrolled_unapproved",
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::PausedByOperator => "paused_by_operator",
            Self::PausedSchemaChange => "paused_schema_change",
            Self::PausedDelivery => "paused_delivery",
        }
    }

    fn is_paused(self) -> bool {
        matches!(
            self,
            Self::PausedByOperator | Self::PausedSchemaChange | Self::PausedDelivery
        )
    }
}

/// The sync state row. Never contains the transport credential; `salt` is
/// deliberately not exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncStateRow {
    pub state: SyncLifecycle,
    pub pause_reason: Option<String>,
    pub installation_id: Option<Uuid>,
    pub endpoint: Option<String>,
    pub allow_private_network: bool,
    pub approved_digest: Option<String>,
    pub member_alias: Option<String>,
    pub gap_count: u64,
    pub gap_since: Option<String>,
    pub consecutive_failures: u64,
    pub next_retry_at: Option<String>,
    pub last_ack_at: Option<String>,
    pub batch_conflict_count: u64,
    pub record_conflict_count: u64,
    pub duplicate_acked_count: u64,
}

/// What the operator approves together with the digest.
#[derive(Debug, Clone)]
pub struct SyncApproval {
    /// The installation-level pool's STABLE local id (not a month-window id:
    /// the local budget's `metered:local-budget/monthly-YYYY-MM` pool id is
    /// month-scoped, so pass `metered:local-budget/monthly`). The ledger
    /// derives the opaque `pool_id` from it with the installation salt.
    pub local_pool_id: String,
    /// Canonical JSON bytes of the approved policy file. The ledger derives
    /// `policy_fingerprint` (HMAC-SHA256 with the installation salt) from it.
    pub canonical_policy: Vec<u8>,
    /// Operator-set display alias; never defaulted from the OS user, host or git.
    pub member_alias: Option<String>,
    pub pricing_version: String,
}

fn now_text() -> String {
    time::OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// Structural endpoint check only; the resolved-address deny-list is the
/// delivery lane's job (ADR-0028 D6). Strict on purpose: `https://host[:port][/path]`,
/// or `http://` for a loopback literal (test use). No userinfo, query,
/// fragment, whitespace or other scheme. The value is never echoed in errors.
fn endpoint_is_acceptable(endpoint: &str) -> bool {
    if endpoint.is_empty()
        || endpoint.len() > 512
        || endpoint
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b' ' | b'\\' | b'?' | b'#'))
    {
        return false;
    }
    let (https, rest) = match endpoint.strip_prefix("https://") {
        Some(r) => (true, r),
        None => match endpoint.strip_prefix("http://") {
            Some(r) => (false, r),
            None => return false,
        },
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(v6) = authority.strip_prefix('[') {
        match v6.split_once(']') {
            Some((h, tail)) if tail.is_empty() || tail.starts_with(':') => format!("[{h}]"),
            _ => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    if host.is_empty() || host == "[]" {
        return false;
    }
    if let Some((_, port)) = authority.rsplit_once(':') {
        if !authority.ends_with(']')
            && !(port.len() <= 5 && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
    }
    https || matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

fn state_err(msg: &'static str) -> LedgerError {
    LedgerError::SyncState(msg)
}

fn sql_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

fn read_state(conn: &Connection) -> Result<SyncStateRow, LedgerError> {
    Ok(conn.query_row(
        "SELECT state, pause_reason, installation_id, endpoint, allow_private_network,
                approved_digest, member_alias, gap_count, gap_since, consecutive_failures,
                next_retry_at, last_ack_at, batch_conflict_count, record_conflict_count,
                duplicate_acked_count
         FROM sync_state WHERE singleton = 1",
        [],
        |r| {
            Ok(SyncStateRow {
                state: SyncLifecycle::from_db(&r.get::<_, String>(0)?),
                pause_reason: r.get(1)?,
                installation_id: r
                    .get::<_, Option<String>>(2)?
                    .and_then(|s| Uuid::parse_str(&s).ok()),
                endpoint: r.get(3)?,
                allow_private_network: r.get::<_, i64>(4)? == 1,
                approved_digest: r.get(5)?,
                member_alias: r.get(6)?,
                gap_count: sql_u64(r.get(7)?),
                gap_since: r.get(8)?,
                consecutive_failures: sql_u64(r.get(9)?),
                next_retry_at: r.get(10)?,
                last_ack_at: r.get(11)?,
                batch_conflict_count: sql_u64(r.get(12)?),
                record_conflict_count: sql_u64(r.get(13)?),
                duplicate_acked_count: sql_u64(r.get(14)?),
            })
        },
    )?)
}

fn bump_gap(conn: &Connection, n: i64, now: &str) -> Result<(), LedgerError> {
    if n > 0 {
        conn.execute(
            "UPDATE sync_state SET gap_count = gap_count + ?1,
                    gap_since = COALESCE(gap_since, ?2) WHERE singleton = 1",
            params![n, now],
        )?;
    }
    Ok(())
}

fn set_state(
    conn: &Connection,
    state: SyncLifecycle,
    reason: Option<&str>,
    now: &str,
) -> Result<(), LedgerError> {
    conn.execute(
        "UPDATE sync_state SET state = ?1, pause_reason = ?2, updated_at = ?3
         WHERE singleton = 1",
        params![state.as_str(), reason, now],
    )?;
    Ok(())
}

/// Digest of the facts a record carries, without `revision` and `record_id`,
/// so identical facts re-recorded do not create a new revision.
fn facts_digest(record: &SyncTaskRecordV1) -> String {
    let mut v = serde_json::to_value(record).expect("a record always serializes");
    if let Some(o) = v.as_object_mut() {
        o.remove("revision");
        o.remove("record_id");
    }
    let bytes = sync_record::canonical_json(&v);
    sync_record::hex(&Sha256::digest(bytes))
}

fn coverage(c: libra_governor_domain::gj3::Coverage) -> SyncCoverage {
    SyncCoverage {
        hooks: c.hooks,
        gateway: c.gateway,
        codex: c.codex,
    }
}

impl LedgerStore {
    /// The sync state (default `not_enrolled`).
    pub fn sync_state(&self) -> Result<SyncStateRow, LedgerError> {
        read_state(&self.conn)
    }

    /// Rows waiting for delivery.
    pub fn sync_outbox_pending(&self) -> Result<u64, LedgerError> {
        Ok(sql_u64(self.conn.query_row(
            "SELECT COUNT(*) FROM sync_outbox",
            [],
            |r| r.get(0),
        )?))
    }

    /// Dead-lettered rows by reason.
    pub fn sync_dead_letter_counts(&self) -> Result<BTreeMap<String, u64>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT reason, COUNT(*) FROM sync_dead_letter GROUP BY reason")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, sql_u64(r.get(1)?))))?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        Ok(rows)
    }

    /// The oldest queued payloads, as they would be sent (the preview source).
    pub fn sync_outbox_payloads(&self, limit: u32) -> Result<Vec<String>, LedgerError> {
        let mut stmt = self
            .conn
            .prepare("SELECT payload FROM sync_outbox ORDER BY seq LIMIT ?1")?;
        let rows = stmt
            .query_map([i64::from(limit)], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// `not_enrolled | disabled -> enrolled_unapproved`. Nothing is queued.
    pub fn sync_enroll(
        &mut self,
        installation_id: Uuid,
        salt: [u8; 32],
        endpoint: &str,
        allow_private_network: bool,
    ) -> Result<(), LedgerError> {
        if !endpoint_is_acceptable(endpoint) {
            return Err(state_err("endpoint is not an acceptable https URL"));
        }
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let st = read_state(&tx)?.state;
        if !matches!(st, SyncLifecycle::NotEnrolled | SyncLifecycle::Disabled) {
            return Err(state_err("already enrolled; disable first to re-enrol"));
        }
        // A fresh enrolment starts with no delivery history from an earlier one.
        tx.execute(
            "UPDATE sync_state SET consecutive_failures = 0, next_retry_at = NULL,
                    last_ack_at = NULL, lease_gap_count = NULL, lease_gap_since = NULL
             WHERE singleton = 1",
            [],
        )?;
        tx.execute(
            "UPDATE sync_state SET installation_id = ?1, salt = ?2, endpoint = ?3,
                    allow_private_network = ?4 WHERE singleton = 1",
            params![
                installation_id.to_string(),
                salt.to_vec(),
                endpoint,
                allow_private_network
            ],
        )?;
        set_state(&tx, SyncLifecycle::EnrolledUnapproved, None, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// Approve the exact field-set digest: `enrolled_unapproved | paused_schema_change
    /// -> active` (also from an `active` or paused state whose approved digest is
    /// not this build's, which is a schema pause not yet recorded). Rows serialized under an older digest are dead-lettered with
    /// reason `schema_changed` and counted in `sync_gap`; nothing already
    /// closed is back-filled.
    pub fn sync_approve(
        &mut self,
        expect_digest: &str,
        approval: &SyncApproval,
    ) -> Result<(), LedgerError> {
        let current = sync_record::field_set_digest();
        if expect_digest != current {
            return Err(state_err("approved digest does not match this build"));
        }
        if approval.local_pool_id.trim().is_empty() || approval.local_pool_id.len() > 256 {
            return Err(state_err("a stable local pool id is required"));
        }
        if approval.canonical_policy.is_empty() {
            return Err(state_err("canonical policy bytes are required"));
        }
        let alias_ok = approval.member_alias.as_deref().is_none_or(|a| {
            (1..=64).contains(&a.len())
                && a.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'-'))
        });
        if !alias_ok {
            return Err(state_err("member alias does not match the contract"));
        }
        if approval.pricing_version.is_empty() || approval.pricing_version.len() > 64 {
            return Err(state_err("pricing version must be 1..=64 characters"));
        }
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let state = read_state(&tx)?;
        // An installation approved under another digest is a schema pause even
        // if no tick or receipt has moved it there yet (the daemon may be
        // stopped after an upgrade), so the operator can re-consent at once.
        let stale_approval = matches!(
            state.state,
            SyncLifecycle::Active | SyncLifecycle::PausedByOperator | SyncLifecycle::PausedDelivery
        ) && state.approved_digest.as_deref() != Some(current.as_str());
        if !stale_approval
            && !matches!(
                state.state,
                SyncLifecycle::EnrolledUnapproved | SyncLifecycle::PausedSchemaChange
            )
        {
            return Err(state_err("approval needs an enrolled, unapproved sync"));
        }
        // The salt never leaves the ledger: both HMACs are computed here.
        let salt: Vec<u8> = tx
            .query_row("SELECT salt FROM sync_state WHERE singleton = 1", [], |r| {
                r.get::<_, Option<Vec<u8>>>(0)
            })?
            .ok_or_else(|| state_err("enrolment has no salt"))?;
        let pool_opaque_id = sync_record::opaque_id(&salt, &approval.local_pool_id);
        let policy_fingerprint = sync_record::policy_fingerprint(&salt, &approval.canonical_policy);
        let stale = tx.execute(
            "INSERT INTO sync_dead_letter (record_id, local_task_id, revision, reason, dead_at, payload)
             SELECT record_id, local_task_id, revision, 'schema_changed', ?1, payload
             FROM sync_outbox WHERE field_set_digest != ?2",
            params![now, current],
        )?;
        tx.execute(
            "DELETE FROM sync_outbox WHERE field_set_digest != ?1",
            [&current],
        )?;
        bump_gap(&tx, i64::try_from(stale).unwrap_or(i64::MAX), &now)?;
        tx.execute(
            "UPDATE sync_state SET approved_digest = ?1, pool_opaque_id = ?2,
                    policy_fingerprint = ?3, member_alias = ?4, pricing_version = ?5,
                    consecutive_failures = 0, next_retry_at = NULL
             WHERE singleton = 1",
            params![
                current,
                pool_opaque_id,
                policy_fingerprint,
                approval.member_alias,
                approval.pricing_version
            ],
        )?;
        set_state(&tx, SyncLifecycle::Active, None, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// `active -> paused_by_operator`: stop enqueuing; queued rows are kept.
    pub fn sync_pause(&mut self) -> Result<(), LedgerError> {
        self.pause_with(SyncLifecycle::PausedByOperator, Some("operator"))
    }

    /// `active -> paused_delivery` with the D9 reason (never record content).
    pub fn sync_pause_delivery(&mut self, reason: &str) -> Result<(), LedgerError> {
        self.pause_with(SyncLifecycle::PausedDelivery, Some(reason))
    }

    fn pause_with(&mut self, to: SyncLifecycle, reason: Option<&str>) -> Result<(), LedgerError> {
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        if read_state(&tx)?.state != SyncLifecycle::Active {
            return Err(state_err("only an active sync can be paused"));
        }
        set_state(&tx, to, reason, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// A build whose field-set digest differs from the one the operator
    /// approved pauses an enrolled installation: `active | paused_by_operator
    /// | paused_delivery -> paused_schema_change` (ADR-0028 D6, D10). Nothing is
    /// sent until `sync approve --expect <new digest>`, which dead-letters the
    /// rows queued under the old digest as `schema_changed` and counts them in
    /// `sync_gap`; there is no backfill and no silent consent migration. It
    /// touches only the sync state row, never admission, budgets or replanning.
    /// Returns whether the state changed. A matching digest, or an installation
    /// that is not yet approved, is left alone and takes no write lock.
    pub fn sync_pause_if_schema_changed(&mut self) -> Result<bool, LedgerError> {
        let current = sync_record::field_set_digest();
        let needs_pause = |st: &SyncStateRow| {
            matches!(
                st.state,
                SyncLifecycle::Active
                    | SyncLifecycle::PausedByOperator
                    | SyncLifecycle::PausedDelivery
            ) && st.approved_digest.as_deref() != Some(current.as_str())
        };
        if !needs_pause(&read_state(&self.conn)?) {
            return Ok(false);
        }
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        if !needs_pause(&read_state(&tx)?) {
            return Ok(false);
        }
        set_state(
            &tx,
            SyncLifecycle::PausedSchemaChange,
            Some("schema_changed"),
            &now,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// `paused_by_operator | paused_delivery -> active`. A schema pause needs
    /// a fresh approval instead.
    pub fn sync_resume(&mut self) -> Result<(), LedgerError> {
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let state = read_state(&tx)?;
        if !matches!(
            state.state,
            SyncLifecycle::PausedByOperator | SyncLifecycle::PausedDelivery
        ) {
            return Err(state_err("nothing to resume"));
        }
        if state.approved_digest.as_deref() != Some(sync_record::field_set_digest().as_str()) {
            set_state(
                &tx,
                SyncLifecycle::PausedSchemaChange,
                Some("schema_changed"),
                &now,
            )?;
            tx.commit()?;
            return Err(state_err("field set changed; approve the new digest"));
        }
        tx.execute(
            "UPDATE sync_state SET consecutive_failures = 0, next_retry_at = NULL
             WHERE singleton = 1",
            [],
        )?;
        set_state(&tx, SyncLifecycle::Active, None, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// Any enrolled state -> `disabled`: clears the outbox, the dead letters,
    /// revisions, the approval and the salt. Idempotent.
    pub fn sync_disable(&mut self) -> Result<(), LedgerError> {
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DELETE FROM sync_outbox; DELETE FROM sync_dead_letter; DELETE FROM sync_task_revisions;",
        )?;
        tx.execute(
            "UPDATE sync_state SET installation_id = NULL, salt = NULL, endpoint = NULL,
                    allow_private_network = 0, approved_digest = NULL, pool_opaque_id = NULL,
                    policy_fingerprint = NULL, member_alias = NULL, pricing_version = NULL,
                    gap_count = 0, gap_since = NULL, consecutive_failures = 0,
                    next_retry_at = NULL, last_ack_at = NULL, batch_conflict_count = 0,
                    record_conflict_count = 0, duplicate_acked_count = 0,
                    lease_gap_count = NULL, lease_gap_since = NULL
             WHERE singleton = 1",
            [],
        )?;
        let st = read_state(&tx)?.state;
        if st != SyncLifecycle::NotEnrolled {
            set_state(&tx, SyncLifecycle::Disabled, None, &now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Keep the pricing version on queued records current. A no-op unless sync
    /// is active and the value changed, so it costs nothing when sync is off.
    pub fn sync_note_pricing_version(&mut self, pricing_version: &str) -> Result<(), LedgerError> {
        // Read first so a sync-off installation takes no write lock.
        let stale: bool = self.conn.query_row(
            "SELECT state = 'active' AND (pricing_version IS NULL OR pricing_version != ?1)
             FROM sync_state WHERE singleton = 1",
            [pricing_version],
            |r| r.get(0),
        )?;
        if stale {
            self.conn.execute(
                "UPDATE sync_state SET pricing_version = ?1
                 WHERE singleton = 1 AND state = 'active'",
                [pricing_version],
            )?;
        }
        Ok(())
    }
}

/// Room left for the batch envelope when sizing a batch by payload bytes.
const BATCH_ENVELOPE_OVERHEAD: usize = 1024;

/// Dead letters kept (oldest dropped past this; they are already counted in
/// `sync_gap`, so dropping one loses no honesty, only the stored copy).
pub const SYNC_DEAD_LETTER_ROW_CAP: i64 = 1_000;

/// What delivery needs to know while sync is `active` and due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDeliveryContext {
    pub installation_id: Uuid,
    /// The enrolled base URL (never the credential).
    pub endpoint: String,
    pub allow_private_network: bool,
    pub approved_digest: String,
    /// The `sync_gap` delta to report with the next batch.
    pub gap_count: u64,
    pub gap_since: Option<String>,
    pub consecutive_failures: u64,
}

/// One queued record as it is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLeasedRecord {
    pub record_id: String,
    /// The canonical JSON stored at enqueue time, byte for byte.
    pub payload: String,
}

/// A leased batch: the same `batch_id` and records until acknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLeasedBatch {
    pub batch_id: Uuid,
    pub records_digest: String,
    /// The `sync_gap` delta fixed when the lease was created. A replay of the
    /// same `batch_id` resends exactly this (the control plane keeps the first).
    pub gap_count: u64,
    pub gap_since: Option<String>,
    pub records: Vec<SyncLeasedRecord>,
}

/// What the control plane said about one record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncDisposition {
    Accepted,
    Duplicate,
    /// Dead-letter with the server's fixed reason code.
    Rejected(String),
    /// Same `record_id`, different digest already stored.
    Conflict,
}

impl LedgerStore {
    /// The delivery context when sync is `active` and no backoff is pending.
    pub fn sync_delivery_due(
        &self,
        now: time::OffsetDateTime,
    ) -> Result<Option<SyncDeliveryContext>, LedgerError> {
        let st = read_state(&self.conn)?;
        if st.state != SyncLifecycle::Active {
            return Ok(None);
        }
        let waiting = st
            .next_retry_at
            .as_deref()
            .and_then(|t| time::OffsetDateTime::parse(t, &Rfc3339).ok())
            .is_some_and(|next| next > now);
        if waiting {
            return Ok(None);
        }
        let (Some(installation_id), Some(endpoint), Some(approved_digest)) =
            (st.installation_id, st.endpoint, st.approved_digest)
        else {
            return Ok(None);
        };
        Ok(Some(SyncDeliveryContext {
            installation_id,
            endpoint,
            allow_private_network: st.allow_private_network,
            approved_digest,
            gap_count: st.gap_count,
            gap_since: st.gap_since,
            consecutive_failures: st.consecutive_failures,
        }))
    }

    /// Whether anything is waiting to be delivered under the approved digest
    /// (an open lease or unleased rows). A cheap read-only check, so an idle
    /// tick touches neither the credential nor the network stack.
    pub fn sync_delivery_work_pending(&self) -> Result<bool, LedgerError> {
        let st = read_state(&self.conn)?;
        let (SyncLifecycle::Active, Some(approved)) = (st.state, st.approved_digest) else {
            return Ok(false);
        };
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sync_outbox
                           WHERE batch_id IS NOT NULL OR field_set_digest = ?1)",
            [approved],
            |r| r.get(0),
        )?)
    }

    /// Lease the next batch. An unacknowledged lease is resumed unchanged
    /// (same `batch_id`, same records, same reported `sync_gap`), so a retry
    /// replays byte-identically. Otherwise the oldest unleased rows under the
    /// approved digest, at most `max_records` and `max_payload_bytes` (always
    /// at least one), get a fresh `batch_id` persisted before anything is sent,
    /// together with the `sync_gap` delta that goes with it. `None` when
    /// nothing waits.
    pub fn sync_lease_batch(
        &mut self,
        max_records: usize,
        max_payload_bytes: usize,
    ) -> Result<Option<SyncLeasedBatch>, LedgerError> {
        // Read-only first: no write transaction unless there is work.
        if !self.sync_delivery_work_pending()? {
            return Ok(None);
        }
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let state = read_state(&tx)?;
        let (SyncLifecycle::Active, Some(approved)) = (state.state, state.approved_digest) else {
            return Ok(None);
        };
        let existing: Option<String> = tx
            .query_row(
                "SELECT batch_id FROM sync_outbox WHERE batch_id IS NOT NULL
                 ORDER BY seq LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let pairs = |sql: &str,
                     arg: rusqlite::types::Value|
         -> Result<Vec<(String, String)>, LedgerError> {
            let mut stmt = tx.prepare(sql)?;
            let rows = stmt
                .query_map([arg], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        };
        let (batch_id, fresh, mut rows) = match &existing {
            Some(id) => {
                let rows = pairs(
                    "SELECT record_id, payload FROM sync_outbox WHERE batch_id = ?1 ORDER BY seq",
                    id.clone().into(),
                )?;
                (
                    Uuid::parse_str(id).map_err(|_| state_err("bad batch id"))?,
                    false,
                    rows,
                )
            }
            None => {
                let rows = pairs(
                    &format!(
                        "SELECT record_id, payload FROM sync_outbox
                         WHERE batch_id IS NULL AND field_set_digest = ?1
                         ORDER BY seq LIMIT {}",
                        max_records.max(1)
                    ),
                    approved.into(),
                )?;
                (Uuid::new_v4(), true, rows)
            }
        };
        if fresh {
            let budget = max_payload_bytes.saturating_sub(BATCH_ENVELOPE_OVERHEAD);
            let mut used = 0usize;
            let mut keep = 0usize;
            for (_, payload) in &rows {
                used = used.saturating_add(payload.len() + 1);
                if keep > 0 && used > budget {
                    break;
                }
                keep += 1;
            }
            rows.truncate(keep);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let payloads: Vec<String> = rows.iter().map(|(_, p)| p.clone()).collect();
        let records_digest = sync_record::records_digest(&payloads)
            .ok_or_else(|| state_err("a stored record is not valid JSON"))?;
        if !fresh {
            // A resumed lease must still be exactly what was persisted: a
            // stored digest that no longer matches the rows is tampering, and
            // such a batch is never sent.
            let stored: Option<String> = tx
                .query_row(
                    "SELECT batch_records_digest FROM sync_outbox WHERE batch_id = ?1 LIMIT 1",
                    [batch_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if stored.as_deref() != Some(records_digest.as_str()) {
                let now = now_text();
                dead_letter_lease(&tx, &batch_id.to_string(), "lease_digest_mismatch", &now)?;
                tx.commit()?;
                return Ok(None);
            }
        }
        let (gap_count, gap_since) = if fresh {
            for (record_id, _) in &rows {
                tx.execute(
                    "UPDATE sync_outbox SET batch_id = ?1, batch_records_digest = ?2
                     WHERE record_id = ?3",
                    params![batch_id.to_string(), records_digest, record_id],
                )?;
            }
            // Fix the delta reported with this batch; a replay resends it.
            tx.execute(
                "UPDATE sync_state SET lease_gap_count = gap_count, lease_gap_since = gap_since
                 WHERE singleton = 1",
                [],
            )?;
            (state.gap_count, state.gap_since)
        } else {
            tx.query_row(
                "SELECT COALESCE(lease_gap_count, 0), lease_gap_since
                 FROM sync_state WHERE singleton = 1",
                [],
                |r| Ok((sql_u64(r.get(0)?), r.get::<_, Option<String>>(1)?)),
            )?
        };
        tx.execute(
            "UPDATE sync_outbox SET attempts = attempts + 1 WHERE batch_id = ?1",
            [batch_id.to_string()],
        )?;
        tx.commit()?;
        Ok(Some(SyncLeasedBatch {
            batch_id,
            records_digest,
            gap_count,
            gap_since,
            records: rows
                .into_iter()
                .map(|(record_id, payload)| SyncLeasedRecord { record_id, payload })
                .collect(),
        }))
    }

    /// Apply a `200` response to a leased batch: delete accepted and duplicate
    /// rows, dead-letter rejected and conflicting ones (counted in the next
    /// `sync_gap` delta), subtract exactly the delta that was reported with
    /// this lease, and clear the failure/backoff state. A late call for a
    /// batch that no longer exists (disabled or re-enrolled meanwhile) changes
    /// nothing.
    pub fn sync_ack_batch(
        &mut self,
        batch_id: &str,
        dispositions: &[(String, SyncDisposition)],
    ) -> Result<(), LedgerError> {
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let (mut duplicates, mut conflicts, mut losses) = (0i64, 0i64, 0i64);
        let mut found_any = false;
        for (record_id, disposition) in dispositions {
            let row: Option<(String, i64, String)> = tx
                .query_row(
                    "SELECT local_task_id, revision, payload FROM sync_outbox
                     WHERE record_id = ?1 AND batch_id = ?2",
                    params![record_id, batch_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((local_task_id, revision, payload)) = row else {
                continue;
            };
            found_any = true;
            let dead_reason = match disposition {
                SyncDisposition::Accepted => None,
                SyncDisposition::Duplicate => {
                    duplicates += 1;
                    None
                }
                SyncDisposition::Rejected(reason) => Some(reason.as_str()),
                SyncDisposition::Conflict => {
                    conflicts += 1;
                    Some("record_conflict")
                }
            };
            if let Some(reason) = dead_reason {
                tx.execute(
                    "INSERT INTO sync_dead_letter
                       (record_id, local_task_id, revision, reason, dead_at, payload)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![record_id, local_task_id, revision, reason, now, payload],
                )?;
                losses += 1;
            }
            tx.execute("DELETE FROM sync_outbox WHERE record_id = ?1", [record_id])?;
        }
        if !found_any {
            // Nothing of this batch is left: it was cleared meanwhile.
            return Ok(());
        }
        // The reported delta is delivered: subtract exactly it (losses that
        // happened while the batch was in flight stay), then add this batch's
        // own. Only an enrolled sync is touched.
        tx.execute(
            "UPDATE sync_state SET
                gap_since = CASE WHEN gap_count <= COALESCE(lease_gap_count, 0)
                                 THEN NULL ELSE gap_since END,
                gap_count = MAX(gap_count - COALESCE(lease_gap_count, 0), 0),
                lease_gap_count = NULL, lease_gap_since = NULL,
                duplicate_acked_count = duplicate_acked_count + ?1,
                record_conflict_count = record_conflict_count + ?2,
                last_ack_at = ?3, consecutive_failures = 0, next_retry_at = NULL
             WHERE singleton = 1
               AND state IN ('active', 'paused_by_operator', 'paused_delivery',
                             'paused_schema_change')",
            params![duplicates, conflicts, now],
        )?;
        bump_gap(&tx, losses, &now)?;
        tx.execute(
            "DELETE FROM sync_dead_letter WHERE id IN (
                SELECT id FROM sync_dead_letter ORDER BY id DESC LIMIT -1 OFFSET ?1)",
            [SYNC_DEAD_LETTER_ROW_CAP],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Give up on a lease that can never be sent as it is (for example a
    /// request over the size cap): dead-letter every row of it with `reason`,
    /// counted in the next `sync_gap` delta, so delivery moves on instead of
    /// looping on it.
    pub fn sync_dead_letter_lease(
        &mut self,
        batch_id: &str,
        reason: &str,
    ) -> Result<(), LedgerError> {
        let now = now_text();
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        dead_letter_lease(&tx, batch_id, reason, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// After a `409`: give the same rows up for re-batching under a fresh
    /// `batch_id` (safe: `record_id` dedup makes redelivery idempotent).
    pub fn sync_rebatch_after_conflict(&mut self, batch_id: &str) -> Result<(), LedgerError> {
        let tx =
            crate::transaction::begin(&mut self.conn, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE sync_outbox SET batch_id = NULL, batch_records_digest = NULL
             WHERE batch_id = ?1",
            [batch_id],
        )?;
        // The next lease takes a fresh snapshot of the gap delta.
        tx.execute(
            "UPDATE sync_state SET batch_conflict_count = batch_conflict_count + 1,
                    lease_gap_count = NULL, lease_gap_since = NULL
             WHERE singleton = 1",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A retryable failure: keep every row and wait until `next_retry_at`.
    pub fn sync_note_failure(&mut self, next_retry_at: &str) -> Result<(), LedgerError> {
        // Only while active: a failure that lands after the operator paused or
        // disabled sync must not write a retry time into that state.
        self.conn.execute(
            "UPDATE sync_state SET consecutive_failures = consecutive_failures + 1,
                    next_retry_at = ?1 WHERE singleton = 1 AND state = 'active'",
            [next_retry_at],
        )?;
        Ok(())
    }
}

/// Move every row of a lease to the dead letters under `reason` and count
/// them in the next `sync_gap` delta; clears the lease's reported gap.
fn dead_letter_lease(
    conn: &Connection,
    batch_id: &str,
    reason: &str,
    now: &str,
) -> Result<(), LedgerError> {
    let moved = conn.execute(
        "INSERT INTO sync_dead_letter (record_id, local_task_id, revision, reason, dead_at, payload)
         SELECT record_id, local_task_id, revision, ?2, ?3, payload
         FROM sync_outbox WHERE batch_id = ?1",
        params![batch_id, reason, now],
    )?;
    conn.execute("DELETE FROM sync_outbox WHERE batch_id = ?1", [batch_id])?;
    conn.execute(
        "UPDATE sync_state SET lease_gap_count = NULL, lease_gap_since = NULL
         WHERE singleton = 1",
        [],
    )?;
    bump_gap(conn, i64::try_from(moved).unwrap_or(i64::MAX), now)?;
    conn.execute(
        "DELETE FROM sync_dead_letter WHERE id IN (
            SELECT id FROM sync_dead_letter ORDER BY id DESC LIMIT -1 OFFSET ?1)",
        [SYNC_DEAD_LETTER_ROW_CAP],
    )?;
    Ok(())
}

/// Called inside the receipt-insert transaction. Never returns an error: a
/// failure rolls back only the enqueue and is counted as a lost record.
pub(crate) fn after_receipt_recorded(
    conn: &Connection,
    task_id: &str,
    context: SyncReceiptContext,
) {
    let state = match read_state(conn) {
        Ok(s) => s,
        Err(_) => return,
    };
    // Default off: nothing at all unless enrolled-and-active or paused.
    if !state.state.is_paused() && state.state != SyncLifecycle::Active {
        return;
    }
    let now = now_text();
    if state.state.is_paused() {
        let _ = bump_gap(conn, 1, &now);
        return;
    }
    if conn.execute_batch("SAVEPOINT sync_enqueue").is_err() {
        return;
    }
    match enqueue_active(conn, task_id, &now, context) {
        Ok(()) => {
            let _ = conn.execute_batch("RELEASE sync_enqueue");
        }
        Err(_) => {
            let _ = conn.execute_batch("ROLLBACK TO sync_enqueue; RELEASE sync_enqueue");
            let _ = bump_gap(conn, 1, &now);
        }
    }
}

/// What `sync_task_revisions` remembers about a task's latest queued revision.
struct RevisionContext {
    outcome_class: Option<String>,
    guarantee: Option<String>,
    max_auto_replans: Option<i64>,
    context_recorded: bool,
}

/// Called inside the transaction that records an AUTHORITATIVE outcome
/// attestation. Queues a new revision only when sync is active, the task
/// already entered sync (a `sync_task_revisions` row exists: nothing is
/// back-filled) and the resolved outcome class differs from the one the last
/// revision carried. The record is rebuilt from the context persisted at
/// receipt time; a task without it queues nothing and is counted in
/// `sync_gap`. Paused sync counts the lost update the same way. Never returns
/// an error: a failure rolls back only the enqueue and is counted as lost.
pub(crate) fn after_outcome_attested(conn: &Connection, task_id: &str) {
    let state = match read_state(conn) {
        Ok(s) => s,
        Err(_) => return,
    };
    if !state.state.is_paused() && state.state != SyncLifecycle::Active {
        return;
    }
    let previous: RevisionContext = match conn
        .query_row(
            "SELECT outcome_class, guarantee, max_auto_replans, context_recorded
             FROM sync_task_revisions WHERE local_task_id = ?1",
            [task_id],
            |r| {
                Ok(RevisionContext {
                    outcome_class: r.get(0)?,
                    guarantee: r.get(1)?,
                    max_auto_replans: r.get(2)?,
                    context_recorded: r.get::<_, i64>(3)? == 1,
                })
            },
        )
        .optional()
    {
        Ok(Some(p)) => p,
        // The task never entered sync (or the read failed): nothing to update.
        Ok(None) | Err(_) => return,
    };
    let row = match LedgerStore::task_rows_on(
        conn,
        &DashboardTaskFilter {
            limit: 1,
            task_id: Some(task_id.to_string()),
            ..Default::default()
        },
    ) {
        Ok(rows) => match rows.into_iter().next() {
            Some(row) => row,
            None => return,
        },
        Err(_) => return,
    };
    let resolved = outcome_class_text(task_facts_view(&row).outcome);
    if previous.outcome_class.as_deref() == Some(resolved) {
        return;
    }
    let now = now_text();
    if state.state.is_paused() {
        let _ = bump_gap(conn, 1, &now);
        return;
    }
    let context = previous
        .context_recorded
        .then(|| previous.guarantee.as_deref().and_then(guarantee_from_text))
        .flatten()
        .and_then(|guarantee| {
            let max_auto_replans = match previous.max_auto_replans {
                None => Some(None),
                Some(m) => u32::try_from(m).ok().map(Some),
            }?;
            Some(SyncReceiptContext {
                guarantee,
                max_auto_replans,
            })
        });
    let Some(context) = context else {
        let _ = bump_gap(conn, 1, &now);
        return;
    };
    if conn.execute_batch("SAVEPOINT sync_enqueue").is_err() {
        return;
    }
    match enqueue_active(conn, task_id, &now, context) {
        Ok(()) => {
            let _ = conn.execute_batch("RELEASE sync_enqueue");
        }
        Err(_) => {
            let _ = conn.execute_batch("ROLLBACK TO sync_enqueue; RELEASE sync_enqueue");
            let _ = bump_gap(conn, 1, &now);
        }
    }
}

/// The task's replan facts (ADR-0028 D10): the automatic count from
/// `replan_state` (a task that never replanned has no row: that is a known 0),
/// the recorded events by closed trigger kind. Never `replan_events.detail`.
/// Anything unreadable, unparseable or self-contradictory is unknown, never 0.
fn replan_facts(conn: &Connection, task_id: &str, max_auto_replans: Option<u32>) -> SyncReplan {
    let Some(max) = max_auto_replans else {
        return SyncReplan::unknown();
    };
    let read = || -> Result<SyncReplan, LedgerError> {
        let count: i64 = conn
            .query_row(
                "SELECT auto_replan_count FROM replan_state WHERE task_id = ?1",
                [task_id],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(0);
        let mut stmt = conn.prepare("SELECT trigger FROM replan_events WHERE task_id = ?1")?;
        let triggers = stmt
            .query_map([task_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut by = SyncReplanByTrigger {
            possible_tool_loop: 0,
            tool_call_count_exceeded: 0,
            manual: 0,
        };
        for raw in triggers {
            match serde_json::from_str::<ReplanTriggerKind>(&raw) {
                Ok(ReplanTriggerKind::PossibleToolLoop) => by.possible_tool_loop += 1,
                Ok(ReplanTriggerKind::ToolCallCountExceeded) => by.tool_call_count_exceeded += 1,
                Ok(ReplanTriggerKind::Manual) => by.manual += 1,
                Err(_) => return Ok(SyncReplan::unknown()),
            }
        }
        let Ok(count) = u64::try_from(count) else {
            return Ok(SyncReplan::unknown());
        };
        Ok(SyncReplan::from_facts(count, by, max))
    };
    read().unwrap_or_else(|_| SyncReplan::unknown())
}

/// The verdict of the task's INITIAL plan (the earliest plan that replaces
/// none), as stored when it was admitted. A plan with no stored verdict is
/// `not_evaluated`; no plan, or a verdict that cannot be read, is `unknown`.
/// The stored verdict is the one after any external policy decision; whether an
/// approval was later granted is not recorded here and is never inferred.
fn admission_facts(conn: &Connection, task_id: &str) -> SyncAdmission {
    let stored: Result<Option<Option<String>>, rusqlite::Error> = conn
        .query_row(
            "SELECT admission_json FROM plans
             WHERE task_id = ?1 AND replaces_plan_id IS NULL
             ORDER BY created_at ASC, rowid ASC LIMIT 1",
            [task_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional();
    match stored {
        Ok(Some(Some(json))) => serde_json::from_str::<Admission>(&json).map_or_else(
            |_| SyncAdmission::unknown(),
            |a| SyncAdmission::from_admission(&a),
        ),
        Ok(Some(None)) => SyncAdmission::not_evaluated(),
        Ok(None) | Err(_) => SyncAdmission::unknown(),
    }
}

impl LedgerStore {
    /// The replan and admission facts of one task, read-only, through the same
    /// derivation the metadata-sync record uses, so the local dashboard and
    /// the synced record can never disagree about a task (ADR-0028 D10).
    /// `max_auto_replans` is the replan budget in force; `None` leaves the
    /// replan block unknown rather than assuming one.
    pub fn task_replan_admission_facts(
        &self,
        task_id: &str,
        max_auto_replans: Option<u32>,
    ) -> (SyncReplan, SyncAdmission) {
        (
            replan_facts(&self.conn, task_id, max_auto_replans),
            admission_facts(&self.conn, task_id),
        )
    }
}

/// The `sync_state` columns `enqueue_active` reads: approved digest, salt,
/// installation id, pool opaque id, policy fingerprint, alias, pricing version.
type ActiveStateColumns = (
    Option<String>,
    Option<Vec<u8>>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// `Ok(())` also covers "nothing to queue" (identical facts, or a digest pause).
fn enqueue_active(
    conn: &Connection,
    task_id: &str,
    now: &str,
    context: SyncReceiptContext,
) -> Result<(), LedgerError> {
    let current_digest = sync_record::field_set_digest();
    let (approved, salt, installation, pool, policy, alias, pricing): ActiveStateColumns = conn
        .query_row(
            "SELECT approved_digest, salt, installation_id, pool_opaque_id, policy_fingerprint,
                member_alias, pricing_version FROM sync_state WHERE singleton = 1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?;
    // A changed field set pauses sync; this task is counted as lost.
    if approved.as_deref() != Some(current_digest.as_str()) {
        set_state(
            conn,
            SyncLifecycle::PausedSchemaChange,
            Some("schema_changed"),
            now,
        )?;
        return bump_gap(conn, 1, now);
    }
    let (Some(salt), Some(installation), Some(pool), Some(policy), Some(pricing)) =
        (salt, installation, pool, policy, pricing)
    else {
        return Err(state_err("active sync is missing its approval"));
    };
    let installation_id =
        Uuid::parse_str(&installation).map_err(|_| state_err("bad installation id"))?;

    let row = LedgerStore::task_rows_on(
        conn,
        &DashboardTaskFilter {
            limit: 1,
            task_id: Some(task_id.to_string()),
            ..Default::default()
        },
    )?
    .into_iter()
    .next()
    .ok_or_else(|| state_err("task row missing"))?;
    let view = task_facts_view(&row);
    let Some(closed) = view.closed else {
        return Err(state_err("task has no receipt"));
    };
    let closed_at = row
        .receipt
        .as_ref()
        .map(|r| r.recorded_at.clone())
        .unwrap_or_default();

    let previous: Option<(i64, String)> = conn
        .query_row(
            "SELECT revision, facts_digest FROM sync_task_revisions WHERE local_task_id = ?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let revision = previous.as_ref().map_or(1, |(r, _)| r + 1);

    let record = SyncTaskRecordV1::build(SyncRecordInputs {
        installation_id,
        revision: u64::try_from(revision).unwrap_or(1),
        task_id_opaque: sync_record::opaque_id(&salt, task_id),
        pool_id_opaque: pool,
        started_at: row.created_at.clone(),
        closed_at,
        duration_ms: closed.duration_ms,
        outcome_class: closed.outcome,
        settled: view.settled,
        held: view.held,
        admission_p50: view.admission_p50,
        admission_p90: view.admission_p90,
        duration_p90_ms: closed.duration_p90_ms,
        // Passed in by the caller from the enforcement mode that was running at
        // receipt; the ledger neither derives nor upgrades it.
        guarantee: context.guarantee,
        replan: replan_facts(conn, task_id, context.max_auto_replans),
        admission: admission_facts(conn, task_id),
        coverage: coverage(closed.coverage),
        pricing_version: pricing,
        policy_fingerprint: policy,
        member_alias: alias,
    })
    .map_err(|_| state_err("record could not be built"))?;

    let digest = facts_digest(&record);
    if previous.as_ref().is_some_and(|(_, d)| *d == digest) {
        return Ok(());
    }
    let payload = String::from_utf8(record.canonical_bytes())
        .map_err(|_| state_err("record is not UTF-8"))?;
    conn.execute(
        "INSERT INTO sync_outbox (record_id, local_task_id, revision, field_set_digest, payload, enqueued_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            record.record_id.to_string(),
            task_id,
            revision,
            current_digest,
            payload,
            now
        ],
    )?;
    conn.execute(
        "INSERT INTO sync_task_revisions (
            local_task_id, revision, facts_digest, guarantee, max_auto_replans,
            context_recorded, outcome_class)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
         ON CONFLICT(local_task_id) DO UPDATE SET
            revision = excluded.revision, facts_digest = excluded.facts_digest,
            guarantee = excluded.guarantee, max_auto_replans = excluded.max_auto_replans,
            context_recorded = 1, outcome_class = excluded.outcome_class",
        params![
            task_id,
            revision,
            digest,
            guarantee_text(context.guarantee),
            context.max_auto_replans.map(i64::from),
            outcome_class_text(closed.outcome)
        ],
    )?;

    // Backpressure: drop the oldest unleased rows over the cap and count them.
    let over: i64 = conn.query_row(
        "SELECT COUNT(*) - ?1 FROM sync_outbox",
        [SYNC_OUTBOX_ROW_CAP],
        |r| r.get(0),
    )?;
    if over > 0 {
        let dropped = conn.execute(
            "DELETE FROM sync_outbox WHERE seq IN (
                SELECT seq FROM sync_outbox WHERE batch_id IS NULL ORDER BY seq LIMIT ?1)",
            [over],
        )?;
        bump_gap(conn, i64::try_from(dropped).unwrap_or(i64::MAX), now)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use libra_governor_domain::{
        CompletionContract, CompletionCriterion, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
        ResourceAmount, TaskIdentity,
    };
    use time::OffsetDateTime;

    /// A fresh random 32-byte salt, as a real enrolment draws one: no test needs a constant.
    fn random_salt() -> [u8; 32] {
        let (first, second) = (Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes());
        std::array::from_fn(|i| if i < 16 { first[i] } else { second[i - 16] })
    }

    /// The enrolment salt every test store shares, drawn once per test process: a test that
    /// derives an identifier itself and compares it with the store's needs the same value twice.
    fn salt() -> [u8; 32] {
        static SALT: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        *SALT.get_or_init(random_salt)
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
    }

    fn approval() -> SyncApproval {
        SyncApproval {
            local_pool_id: "metered:local-budget/monthly".into(),
            canonical_policy: b"{\"cap\":1}".to_vec(),
            member_alias: None,
            pricing_version: "pricing-test".into(),
        }
    }

    fn active_store() -> LedgerStore {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        s
    }

    /// One task with a plan; returns the task id and the plan to receipt.
    fn seed_task(store: &mut LedgerStore) -> (TaskIdentity, ExecutionPlan, CompletionContract) {
        let identity = TaskIdentity::new(None);
        store.insert_task(&identity, now()).unwrap();
        let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        store
            .insert_contract(identity.id, &contract, now())
            .unwrap();
        let plan = ExecutionPlan::new(identity.id, contract.revision, None, now());
        store.insert_plan(&plan).unwrap();
        (identity, plan, contract)
    }

    fn receipt(
        id: &TaskIdentity,
        plan: &ExecutionPlan,
        c: &CompletionContract,
        tokens: u64,
    ) -> ExecutionReceipt {
        ExecutionReceipt::new(
            id.id,
            c.revision,
            plan.id,
            60,
            vec![ResourceAmount::Tokens(tokens)],
            ExecutionOutcome::Unknown,
            // Distinct, ordered times so "the newest receipt" is unambiguous.
            now() + time::Duration::seconds(tokens as i64),
        )
        .with_provider(Some("claude-code".into()))
    }

    fn queued(store: &LedgerStore) -> Vec<serde_json::Value> {
        store
            .sync_outbox_payloads(1000)
            .unwrap()
            .iter()
            .map(|p| serde_json::from_str(p).unwrap())
            .collect()
    }

    #[test]
    fn default_state_is_not_enrolled_and_a_receipt_queues_nothing() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::NotEnrolled);
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn the_queued_record_carries_the_guarantee_the_writer_passed_in() {
        use libra_governor_domain::sync_record::SyncGuarantee as G;
        for (given, wire) in [
            (
                G::AdmissionBoundedCooperative,
                "admission_bounded_cooperative",
            ),
            (
                G::GatewayReservedModelledWorstCase,
                "gateway_reserved_modelled_worst_case",
            ),
            (G::Unknown, "unknown"),
        ] {
            let mut s = active_store();
            let (id, plan, c) = seed_task(&mut s);
            s.insert_receipt_with_sync_guarantee(&receipt(&id, &plan, &c, 10), given)
                .unwrap();
            assert_eq!(queued(&s)[0]["guarantee"], wire);
        }
    }

    #[test]
    fn a_receipt_written_without_a_guarantee_is_unknown_never_a_stronger_label() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(queued(&s)[0]["guarantee"], "unknown");
    }

    #[test]
    fn enrolled_but_unapproved_queues_nothing_and_approval_does_not_backfill() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn an_active_close_queues_one_schema_valid_allowlisted_record() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        let rows = queued(&s);
        assert_eq!(rows.len(), 1);
        let schema: serde_json::Value =
            serde_json::from_str(sync_record::TASK_RECORD_SCHEMA_JSON).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(
            validator.is_valid(&rows[0]),
            "{:?}",
            validator.validate(&rows[0])
        );
        assert_eq!(rows[0]["revision"], 1);
        assert_eq!(rows[0]["settled"]["value"], 10);
        assert_eq!(rows[0]["settled"]["source"], "hooks_transcript");
        // Only opaque ids leave the ledger: the local task id never appears.
        let payload = s.sync_outbox_payloads(10).unwrap().remove(0);
        assert!(!payload.contains(&id.id.to_string()));
        assert!(rows[0]["member_alias"].is_null());
    }

    #[test]
    fn re_recording_identical_facts_is_idempotent_and_changed_facts_bump_the_revision() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        // A second plan's receipt with the same facts supersedes nothing.
        let plan2 = ExecutionPlan::new(id.id, c.revision, None, now());
        s.insert_plan(&plan2).unwrap();
        s.insert_receipt(&receipt(&id, &plan2, &c, 10)).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
        // Changed facts: revision 2, a distinct deterministic record id.
        let plan3 = ExecutionPlan::new(id.id, c.revision, None, now());
        s.insert_plan(&plan3).unwrap();
        s.insert_receipt(&receipt(&id, &plan3, &c, 99)).unwrap();
        let rows = queued(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["revision"], 1);
        assert_eq!(rows[1]["revision"], 2);
        assert_ne!(rows[0]["record_id"], rows[1]["record_id"]);
        assert_eq!(rows[0]["task_id"], rows[1]["task_id"]);
    }

    /// An authoritative attestation bound to the receipt's plan.
    fn attest_authoritative(
        s: &mut LedgerStore,
        id: &TaskIdentity,
        plan: &ExecutionPlan,
        key: &str,
        kind: &str,
    ) -> crate::RecordAttestationOutcome {
        s.record_outcome_attestation(
            key,
            id.id,
            Some(plan.id),
            "provider",
            Some("example-provider"),
            kind,
            "[]",
            key,
            true,
            now(),
        )
        .unwrap()
    }

    #[test]
    fn a_receipt_persists_the_context_a_late_attestation_needs() {
        use libra_governor_domain::sync_record::SyncGuarantee as G;
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt_with_sync_context(
            &receipt(&id, &plan, &c, 10),
            SyncReceiptContext {
                guarantee: G::GatewayReservedModelledWorstCase,
                max_auto_replans: Some(3),
            },
        )
        .unwrap();
        let stored: (Option<String>, Option<i64>, i64, Option<String>) = s
            .conn
            .query_row(
                "SELECT guarantee, max_auto_replans, context_recorded, outcome_class
                 FROM sync_task_revisions WHERE local_task_id = ?1",
                [id.id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (
                Some("gateway_reserved_modelled_worst_case".to_string()),
                Some(3),
                1,
                Some("unattested".to_string())
            )
        );
    }

    #[test]
    fn a_late_authoritative_outcome_queues_the_next_revision_with_the_persisted_context() {
        use libra_governor_domain::sync_record::SyncGuarantee as G;
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt_with_sync_context(
            &receipt(&id, &plan, &c, 10),
            SyncReceiptContext {
                guarantee: G::GatewayReservedModelledWorstCase,
                max_auto_replans: Some(3),
            },
        )
        .unwrap();
        assert_eq!(queued(&s)[0]["outcome_class"], "unattested");

        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");

        let rows = queued(&s);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["revision"], 2);
        assert_eq!(rows[1]["outcome_class"], "succeeded");
        assert_eq!(rows[1]["guarantee"], "gateway_reserved_modelled_worst_case");
        assert_eq!(rows[1]["replan"], rows[0]["replan"]);
        assert_eq!(rows[1]["task_id"], rows[0]["task_id"]);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn an_unverified_attestation_never_queues_a_revision() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.record_outcome_attestation(
            "u1",
            id.id,
            Some(plan.id),
            "unverified",
            Some("unverified:self-claim"),
            "completed",
            "[]",
            "u1",
            false,
            now(),
        )
        .unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn a_duplicate_attestation_queues_no_further_revision() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
        assert_eq!(
            attest_authoritative(&mut s, &id, &plan, "late-1", "completed"),
            crate::RecordAttestationOutcome::Duplicate
        );
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
    }

    #[test]
    fn a_conflicting_late_attestation_queues_the_task_back_as_unattested() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");
        attest_authoritative(&mut s, &id, &plan, "late-2", "failed");
        let rows = queued(&s);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1]["outcome_class"], "succeeded");
        assert_eq!(rows[2]["revision"], 3);
        assert_eq!(rows[2]["outcome_class"], "unattested");
    }

    #[test]
    fn a_late_attestation_while_paused_is_counted_in_sync_gap_and_queues_nothing() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.sync_pause().unwrap();
        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
    }

    #[test]
    fn a_late_attestation_never_guesses_missing_context() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        // A revision queued before the context was persisted.
        s.conn
            .execute(
                "UPDATE sync_task_revisions SET context_recorded = 0, guarantee = NULL",
                [],
            )
            .unwrap();
        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
    }

    #[test]
    fn a_late_attestation_for_a_task_that_never_entered_sync_writes_nothing() {
        // Not enrolled: nothing anywhere.
        let mut off = LedgerStore::open_in_memory().unwrap();
        let (id, plan, c) = seed_task(&mut off);
        off.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        attest_authoritative(&mut off, &id, &plan, "late-1", "completed");
        let revisions: i64 = off
            .conn
            .query_row("SELECT COUNT(*) FROM sync_task_revisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!((off.sync_outbox_pending().unwrap(), revisions), (0, 0));
        assert_eq!(off.sync_state().unwrap().gap_count, 0);

        // Closed before sync was enabled: approval never back-fills.
        let mut s = LedgerStore::open_in_memory().unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        attest_authoritative(&mut s, &id, &plan, "late-1", "completed");
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn pause_counts_each_close_in_sync_gap_and_resume_restores_queueing() {
        let mut s = active_store();
        s.sync_pause().unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::PausedByOperator);
        assert_eq!((s.sync_outbox_pending().unwrap(), st.gap_count), (0, 1));
        assert!(st.gap_since.is_some());
        s.sync_resume().unwrap();
        let (id2, plan2, c2) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id2, &plan2, &c2, 5)).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
    }

    #[test]
    fn a_changed_field_set_pauses_and_reapproval_dead_letters_old_rows() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        // Simulate a build whose digest differs from the approved one.
        s.conn
            .execute("UPDATE sync_state SET approved_digest = 'old'", [])
            .unwrap();
        s.conn
            .execute("UPDATE sync_outbox SET field_set_digest = 'old'", [])
            .unwrap();
        let (id2, plan2, c2) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id2, &plan2, &c2, 5)).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::PausedSchemaChange);
        assert_eq!(st.gap_count, 1);
        // Resume is refused: a schema pause needs a fresh approval.
        assert!(s.sync_resume().is_err());
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(
            s.sync_dead_letter_counts().unwrap().get("schema_changed"),
            Some(&1)
        );
        assert_eq!(s.sync_state().unwrap().gap_count, 2);
        assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::Active);
    }

    #[test]
    fn approval_must_name_this_builds_digest() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        assert!(s.sync_approve(&"0".repeat(64), &approval()).is_err());
        assert_eq!(
            s.sync_state().unwrap().state,
            SyncLifecycle::EnrolledUnapproved
        );
        let mut bad = approval();
        bad.local_pool_id = " ".into();
        assert!(s
            .sync_approve(&sync_record::field_set_digest(), &bad)
            .is_err());
    }

    #[test]
    fn disable_clears_the_outbox_and_the_approval() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.sync_disable().unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::Disabled);
        assert!(st.approved_digest.is_none() && st.installation_id.is_none());
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        // Disabled behaves like not enrolled: nothing is queued or counted.
        let (id2, plan2, c2) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id2, &plan2, &c2, 5)).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn overflow_drops_the_oldest_rows_and_counts_them() {
        let mut s = active_store();
        // Fill past the cap cheaply by inserting raw rows, then close one task.
        s.conn
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {SYNC_OUTBOX_ROW_CAP})
                 INSERT INTO sync_outbox (record_id, local_task_id, revision, field_set_digest, payload, enqueued_at)
                 SELECT 'r' || i, 't' || i, 1, 'd', '{{}}', 'x' FROM n;"
            ))
            .unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), SYNC_OUTBOX_ROW_CAP as u64);
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
    }

    #[test]
    fn a_failing_enqueue_never_fails_the_receipt() {
        let mut s = active_store();
        // Break the approval so the enqueue errors.
        s.conn
            .execute("UPDATE sync_state SET salt = NULL", [])
            .unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert!(s.receipt_exists(id.id, plan.id).unwrap());
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
    }

    #[test]
    fn read_only_open_still_refuses_a_non_latest_schema_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("l.sqlite3");
        drop(LedgerStore::open(&path).unwrap());
        {
            let c = Connection::open(&path).unwrap();
            let latest = crate::latest_known_version();
            c.execute("DELETE FROM schema_migrations WHERE version = ?1", [latest])
                .unwrap();
        }
        let latest = crate::latest_known_version();
        match LedgerStore::open_read_only(&path) {
            Err(LedgerError::SchemaNotCurrent { found, expected })
                if found == latest - 1 && expected == latest => {}
            other => panic!("unexpected: {:?}", other.map(|_| ())),
        }
    }

    fn enrolled_store() -> LedgerStore {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s
    }

    #[test]
    fn approval_rejects_a_bad_alias_pricing_version_pool_or_fingerprint() {
        let digest = sync_record::field_set_digest();
        type Mutator = Box<dyn Fn(&mut SyncApproval)>;
        let cases: Vec<(&str, Mutator)> = vec![
            (
                "alias with a slash",
                Box::new(|a| a.member_alias = Some("a/b".into())),
            ),
            (
                "empty alias",
                Box::new(|a| a.member_alias = Some(String::new())),
            ),
            (
                "65-char alias",
                Box::new(|a| a.member_alias = Some("a".repeat(65))),
            ),
            (
                "empty pricing",
                Box::new(|a| a.pricing_version = String::new()),
            ),
            (
                "65-char pricing",
                Box::new(|a| a.pricing_version = "p".repeat(65)),
            ),
            ("blank pool id", Box::new(|a| a.local_pool_id = "  ".into())),
            (
                "oversize pool id",
                Box::new(|a| a.local_pool_id = "p".repeat(257)),
            ),
            (
                "empty policy",
                Box::new(|a| a.canonical_policy = Vec::new()),
            ),
        ];
        for (name, mutate) in cases {
            let mut s = enrolled_store();
            let mut a = approval();
            mutate(&mut a);
            assert!(s.sync_approve(&digest, &a).is_err(), "{name}");
            assert_eq!(
                s.sync_state().unwrap().state,
                SyncLifecycle::EnrolledUnapproved,
                "{name}: a refused approval changes nothing"
            );
        }
    }

    #[test]
    fn approval_accepts_boundary_values() {
        let mut s = enrolled_store();
        let mut a = approval();
        a.member_alias = Some("A".repeat(64));
        a.pricing_version = "p".repeat(64);
        s.sync_approve(&sync_record::field_set_digest(), &a)
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::Active);
        assert_eq!(st.member_alias.as_deref(), Some(&*"A".repeat(64)));
    }

    #[test]
    fn approval_needs_an_enrolled_sync() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        assert!(s
            .sync_approve(&sync_record::field_set_digest(), &approval())
            .is_err());
        let mut active = active_store();
        assert!(active
            .sync_approve(&sync_record::field_set_digest(), &approval())
            .is_err());
    }

    #[test]
    fn pricing_note_is_inert_when_sync_is_off_and_applies_only_when_active_and_changed() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_note_pricing_version("p-1").unwrap();
        assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::NotEnrolled);
        let pricing = |s: &LedgerStore| -> Option<String> {
            s.conn
                .query_row("SELECT pricing_version FROM sync_state", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(pricing(&s), None);
        // Enrolled but unapproved: still inert.
        let mut e = enrolled_store();
        e.sync_note_pricing_version("p-1").unwrap();
        assert_eq!(pricing(&e), None);
        // Active: changes apply; an unchanged value is not rewritten.
        let mut a = active_store();
        assert_eq!(pricing(&a).as_deref(), Some("pricing-test"));
        a.sync_note_pricing_version("p-2").unwrap();
        assert_eq!(pricing(&a).as_deref(), Some("p-2"));
        let before = a.sync_state().unwrap();
        a.sync_note_pricing_version("p-2").unwrap();
        assert_eq!(a.sync_state().unwrap(), before);
    }

    #[test]
    fn re_enrolling_after_disable_restarts_revisions_under_the_new_salt() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        let first = queued(&s).remove(0);
        s.sync_disable().unwrap();
        // A second enrolment without disable is refused.
        let other = random_salt();
        s.sync_enroll(Uuid::new_v4(), other, "https://sync.example.test", false)
            .unwrap();
        assert!(s
            .sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .is_err());
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        // Same task, new facts: revision restarts at 1 and the opaque id differs.
        let plan2 = ExecutionPlan::new(id.id, c.revision, None, now());
        s.insert_plan(&plan2).unwrap();
        s.insert_receipt(&receipt(&id, &plan2, &c, 20)).unwrap();
        let rows = queued(&s);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["revision"], 1);
        assert_ne!(rows[0]["task_id"], first["task_id"]);
        assert_ne!(rows[0]["installation_id"], first["installation_id"]);
    }

    #[test]
    fn the_sync_state_never_exposes_the_salt_or_a_credential() {
        let s = active_store();
        let dbg = format!("{:?}", s.sync_state().unwrap());
        assert!(!dbg.to_lowercase().contains("salt"));
        assert!(!dbg.to_lowercase().contains("credential"));
    }

    #[test]
    fn pause_and_resume_need_the_right_state() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        assert!(s.sync_pause().is_err());
        assert!(s.sync_resume().is_err());
        let mut a = active_store();
        a.sync_pause_delivery("credential_rejected").unwrap();
        let st = a.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::PausedDelivery);
        assert_eq!(st.pause_reason.as_deref(), Some("credential_rejected"));
        a.sync_resume().unwrap();
        assert_eq!(a.sync_state().unwrap().state, SyncLifecycle::Active);
        assert!(a.sync_resume().is_err());
    }

    #[test]
    fn disable_on_a_never_enrolled_ledger_stays_not_enrolled() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_disable().unwrap();
        assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::NotEnrolled);
    }

    #[test]
    fn a_gap_since_is_set_once_and_kept_across_further_losses() {
        let mut s = active_store();
        s.sync_pause().unwrap();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        let first = s.sync_state().unwrap().gap_since;
        assert!(first.is_some());
        let (id2, plan2, c2) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id2, &plan2, &c2, 20)).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.gap_count, 2);
        assert_eq!(st.gap_since, first);
    }

    #[test]
    fn approval_derives_the_opaque_pool_id_and_fingerprint_with_the_enrolment_salt() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        let rec = queued(&s).remove(0);
        assert_eq!(
            rec["pool_id"],
            sync_record::opaque_id(&salt(), "metered:local-budget/monthly")
        );
        assert_eq!(
            rec["policy_fingerprint"],
            sync_record::policy_fingerprint(&salt(), b"{\"cap\":1}")
        );
        // A different salt gives different identifiers for the same inputs.
        let mut other = LedgerStore::open_in_memory().unwrap();
        other
            .sync_enroll(
                Uuid::new_v4(),
                random_salt(),
                "https://sync.example.test",
                false,
            )
            .unwrap();
        other
            .sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        let (id2, plan2, c2) = seed_task(&mut other);
        other
            .insert_receipt(&receipt(&id2, &plan2, &c2, 10))
            .unwrap();
        let rec2 = queued(&other).remove(0);
        assert_ne!(rec["pool_id"], rec2["pool_id"]);
        assert_ne!(rec["policy_fingerprint"], rec2["policy_fingerprint"]);
    }

    #[test]
    fn enrolment_accepts_only_plain_https_endpoints_and_never_echoes_a_rejected_one() {
        let ok = [
            "https://sync.example.test",
            "https://sync.example.test:8443/v1",
            "https://[2001:db8::1]:443/",
            "http://127.0.0.1:8080",
            "http://localhost/x",
        ];
        for e in ok {
            let mut s = LedgerStore::open_in_memory().unwrap();
            s.sync_enroll(Uuid::new_v4(), salt(), e, false)
                .unwrap_or_else(|_| panic!("should accept {e}"));
        }
        let bad = [
            "",
            "ftp://sync.example.test",
            "file:///etc/passwd",
            "sync.example.test",
            "http://sync.example.test",
            "https://user:pw@sync.example.test",
            "https://user@sync.example.test",
            "https://sync.example.test/?token=abc",
            "https://sync.example.test/#frag",
            "https://",
            "https://:443",
            "https://sync.example.test:notaport",
            "https://sync.example.test:123456",
            "https://sync .example.test",
            "https://sync.example.test\\evil",
            "https://[::1",
        ];
        for e in bad {
            let mut s = LedgerStore::open_in_memory().unwrap();
            let err = s
                .sync_enroll(Uuid::new_v4(), salt(), e, false)
                .expect_err(e)
                .to_string();
            assert!(e.is_empty() || !err.contains(e), "error echoed {e}");
            assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::NotEnrolled);
        }
        let long = format!("https://{}.test", "a".repeat(600));
        assert!(LedgerStore::open_in_memory()
            .unwrap()
            .sync_enroll(Uuid::new_v4(), salt(), &long, false)
            .is_err());
    }

    #[test]
    fn a_default_off_receipt_leaves_the_sync_state_row_byte_identical() {
        let dump = |s: &LedgerStore| -> Vec<Option<String>> {
            let mut stmt = s.conn.prepare("SELECT * FROM sync_state").unwrap();
            let n = stmt.column_count();
            stmt.query_row([], |r| {
                (0..n)
                    .map(|i| {
                        Ok(match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => None,
                            v => Some(format!("{v:?}")),
                        })
                    })
                    .collect()
            })
            .unwrap()
        };
        let mut s = LedgerStore::open_in_memory().unwrap();
        let seed = dump(&s);
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        s.sync_note_pricing_version("p-1").unwrap();
        assert_eq!(dump(&s), seed);
        for table in ["sync_outbox", "sync_dead_letter", "sync_task_revisions"] {
            let n: i64 = s
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table}");
        }
    }

    // ---- delivery: lease, ack, dead-letter, retry (HORO-2912) ----------------

    /// An active store with `n` distinct closed tasks queued.
    fn queued_store(n: u64) -> LedgerStore {
        let mut s = active_store();
        for i in 0..n {
            let (id, plan, c) = seed_task(&mut s);
            s.insert_receipt(&receipt(&id, &plan, &c, 10 + i)).unwrap();
        }
        assert_eq!(s.sync_outbox_pending().unwrap(), n);
        s
    }

    fn dispositions(
        b: &SyncLeasedBatch,
        kinds: Vec<SyncDisposition>,
    ) -> Vec<(String, SyncDisposition)> {
        b.records
            .iter()
            .map(|r| r.record_id.clone())
            .zip(kinds)
            .collect()
    }

    #[test]
    fn lease_takes_the_oldest_rows_and_persists_the_batch_before_any_send() {
        let mut s = queued_store(5);
        let b = s.sync_lease_batch(3, usize::MAX).unwrap().unwrap();
        assert_eq!(b.records.len(), 3);
        let oldest: Vec<String> = s.sync_outbox_payloads(3).unwrap();
        let leased: Vec<String> = b.records.iter().map(|r| r.payload.clone()).collect();
        assert_eq!(leased, oldest);
        assert_eq!(
            b.records_digest,
            sync_record::records_digest(&leased).unwrap()
        );
        let persisted: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sync_outbox WHERE batch_id = ?1 AND batch_records_digest = ?2",
                params![b.batch_id.to_string(), b.records_digest],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(persisted, 3);
    }

    #[test]
    fn an_unacknowledged_lease_is_resumed_byte_identically() {
        let mut s = queued_store(4);
        let first = s.sync_lease_batch(2, usize::MAX).unwrap().unwrap();
        // More rows arrive meanwhile; the open lease still wins.
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 99)).unwrap();
        let again = s.sync_lease_batch(100, usize::MAX).unwrap().unwrap();
        assert_eq!(again, first);
        let attempts: i64 = s
            .conn
            .query_row(
                "SELECT MAX(attempts) FROM sync_outbox WHERE batch_id = ?1",
                [first.batch_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn lease_respects_the_record_and_byte_caps_but_always_takes_one() {
        let mut s = queued_store(5);
        let one = s.sync_lease_batch(100, 1).unwrap().unwrap();
        assert_eq!(one.records.len(), 1);
        let mut s = queued_store(5);
        let len = s.sync_outbox_payloads(1).unwrap()[0].len();
        let b = s
            .sync_lease_batch(100, BATCH_ENVELOPE_OVERHEAD + 2 * (len + 1))
            .unwrap()
            .unwrap();
        assert!((1..=2).contains(&b.records.len()), "{}", b.records.len());
        let mut s = queued_store(5);
        assert_eq!(
            s.sync_lease_batch(2, usize::MAX)
                .unwrap()
                .unwrap()
                .records
                .len(),
            2
        );
    }

    #[test]
    fn nothing_is_leased_unless_sync_is_active_and_rows_wait() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        let mut a = active_store();
        assert!(a.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        let mut q = queued_store(1);
        q.sync_pause().unwrap();
        assert!(q.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        assert!(q
            .sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .is_none());
    }

    #[test]
    fn ack_applies_each_disposition() {
        let mut s = queued_store(4);
        let b = s.sync_lease_batch(4, usize::MAX).unwrap().unwrap();
        let d = dispositions(
            &b,
            vec![
                SyncDisposition::Accepted,
                SyncDisposition::Duplicate,
                SyncDisposition::Rejected("gj3_mismatch".into()),
                SyncDisposition::Conflict,
            ],
        );
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        let dead = s.sync_dead_letter_counts().unwrap();
        assert_eq!(dead.get("gj3_mismatch"), Some(&1));
        assert_eq!(dead.get("record_conflict"), Some(&1));
        let st = s.sync_state().unwrap();
        assert_eq!(st.duplicate_acked_count, 1);
        assert_eq!(st.record_conflict_count, 1);
        // Both dead letters count toward the next sync_gap delta.
        assert_eq!(st.gap_count, 2);
        assert!(st.gap_since.is_some());
        assert!(st.last_ack_at.is_some());
        assert_eq!((st.consecutive_failures, st.next_retry_at), (0, None));
    }

    #[test]
    fn ack_subtracts_the_reported_gap_and_keeps_losses_that_happened_in_flight() {
        let mut s = queued_store(1);
        s.conn
            .execute(
                "UPDATE sync_state SET gap_count = 3, gap_since = '2026-12-04T00:00:00Z'",
                [],
            )
            .unwrap();
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        // Reported 3; two more were lost while the batch was in flight.
        s.conn
            .execute("UPDATE sync_state SET gap_count = 5", [])
            .unwrap();
        let d = dispositions(&b, vec![SyncDisposition::Accepted]);
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.gap_count, 2);
        assert!(st.gap_since.is_some(), "the earliest loss stays");
        // A fully reported gap clears the count and the time together.
        let mut s = queued_store(1);
        s.conn
            .execute(
                "UPDATE sync_state SET gap_count = 3, gap_since = '2026-12-04T00:00:00Z'",
                [],
            )
            .unwrap();
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        let d = dispositions(&b, vec![SyncDisposition::Accepted]);
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.gap_count, st.gap_since), (0, None));
    }

    #[test]
    fn rebatching_after_a_409_frees_the_rows_for_a_fresh_batch_id() {
        let mut s = queued_store(2);
        let first = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        s.sync_rebatch_after_conflict(&first.batch_id.to_string())
            .unwrap();
        let second = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_ne!(second.batch_id, first.batch_id);
        assert_eq!(second.records, first.records);
        assert_eq!(s.sync_state().unwrap().batch_conflict_count, 1);
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
    }

    #[test]
    fn a_failure_keeps_the_rows_and_delays_the_next_attempt() {
        let mut s = queued_store(1);
        let now = OffsetDateTime::now_utc();
        assert!(s.sync_delivery_due(now).unwrap().is_some());
        let later = now + time::Duration::seconds(60);
        s.sync_note_failure(&later.format(&Rfc3339).unwrap())
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.consecutive_failures, 1);
        assert_eq!(s.sync_outbox_pending().unwrap(), 1);
        assert!(s.sync_delivery_due(now).unwrap().is_none());
        let ctx = s
            .sync_delivery_due(later + time::Duration::seconds(1))
            .unwrap()
            .unwrap();
        assert_eq!(ctx.consecutive_failures, 1);
        assert_eq!(ctx.endpoint, "https://sync.example.test");
        assert_eq!(ctx.approved_digest, sync_record::field_set_digest());
    }

    #[test]
    fn a_pause_keeps_a_lease_and_resume_replays_the_same_batch() {
        let mut s = queued_store(2);
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        s.sync_pause_delivery("credential_rejected").unwrap();
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        s.sync_resume().unwrap();
        assert_eq!(s.sync_lease_batch(10, usize::MAX).unwrap().unwrap(), b);
    }

    #[test]
    fn rows_under_an_old_digest_are_never_leased() {
        let mut s = queued_store(2);
        s.conn
            .execute("UPDATE sync_outbox SET field_set_digest = 'old'", [])
            .unwrap();
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
    }

    #[test]
    fn dead_letters_are_bounded() {
        let mut s = queued_store(1);
        s.conn
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {SYNC_DEAD_LETTER_ROW_CAP})
                 INSERT INTO sync_dead_letter (record_id, local_task_id, revision, reason, dead_at, payload)
                 SELECT 'd' || i, 't', 1, 'x', 'now', '{{}}' FROM n;"
            ))
            .unwrap();
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        let d = dispositions(&b, vec![SyncDisposition::Rejected("gj3_mismatch".into())]);
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        let total: u64 = s.sync_dead_letter_counts().unwrap().values().sum();
        assert_eq!(total, SYNC_DEAD_LETTER_ROW_CAP as u64);
        assert_eq!(
            s.sync_dead_letter_counts().unwrap().get("gj3_mismatch"),
            Some(&1),
            "the newest dead letter is kept"
        );
    }

    // ---- review fixes (HORO-2912): replay gap, late writes, idle, tamper ------

    #[test]
    fn a_replay_resends_the_gap_reported_at_lease_time_and_ack_subtracts_only_that() {
        let mut s = queued_store(1);
        s.conn
            .execute(
                "UPDATE sync_state SET gap_count = 3, gap_since = '2026-12-04T00:00:00Z'",
                [],
            )
            .unwrap();
        let first = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_eq!(
            (first.gap_count, first.gap_since.as_deref()),
            (3, Some("2026-12-04T00:00:00Z"))
        );
        // Two more losses before the retry: the replay must NOT change.
        s.conn
            .execute(
                "UPDATE sync_state SET gap_count = 5, gap_since = '2026-12-01T00:00:00Z'",
                [],
            )
            .unwrap();
        let replay = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_eq!(replay, first);
        let d = dispositions(&replay, vec![SyncDisposition::Accepted]);
        s.sync_ack_batch(&replay.batch_id.to_string(), &d).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.gap_count, 2, "only the reported 3 is subtracted");
        assert!(st.gap_since.is_some());
        // The extra losses go out with the next fresh batch.
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 77)).unwrap();
        let next = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_ne!(next.batch_id, first.batch_id);
        assert_eq!(next.gap_count, 2);
        assert!(next.gap_since.is_some());
    }

    #[test]
    fn a_rebatch_takes_a_fresh_gap_snapshot() {
        let mut s = queued_store(1);
        s.conn
            .execute(
                "UPDATE sync_state SET gap_count = 1, gap_since = '2026-12-04T00:00:00Z'",
                [],
            )
            .unwrap();
        let first = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        s.conn
            .execute("UPDATE sync_state SET gap_count = 4", [])
            .unwrap();
        s.sync_rebatch_after_conflict(&first.batch_id.to_string())
            .unwrap();
        let second = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_eq!(second.gap_count, 4);
    }

    #[test]
    fn a_late_ack_after_disable_or_reenrol_changes_nothing() {
        let mut s = queued_store(2);
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        s.sync_disable().unwrap();
        let d = dispositions(
            &b,
            vec![
                SyncDisposition::Accepted,
                SyncDisposition::Rejected("gj3_mismatch".into()),
            ],
        );
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::Disabled);
        assert_eq!((st.last_ack_at, st.gap_count), (None, 0));
        assert!(s.sync_dead_letter_counts().unwrap().is_empty());
        // Re-enrol and approve: the old in-flight ack still finds no rows.
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        s.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.last_ack_at, st.gap_count), (None, 0));
        assert!(s.sync_dead_letter_counts().unwrap().is_empty());
    }

    #[test]
    fn a_late_failure_never_writes_a_retry_time_into_a_paused_or_disabled_sync() {
        let mut s = queued_store(1);
        s.sync_pause().unwrap();
        s.sync_note_failure("2999-01-01T00:00:00Z").unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.consecutive_failures, st.next_retry_at), (0, None));
        s.sync_disable().unwrap();
        s.sync_note_failure("2999-01-01T00:00:00Z").unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.consecutive_failures, st.next_retry_at), (0, None));
    }

    #[test]
    fn enrolment_and_approval_leave_no_stale_backoff_behind() {
        let mut s = queued_store(1);
        s.sync_note_failure("2999-01-01T00:00:00Z").unwrap();
        assert_eq!(s.sync_state().unwrap().consecutive_failures, 1);
        s.sync_disable().unwrap();
        s.sync_enroll(Uuid::new_v4(), salt(), "https://sync.example.test", false)
            .unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.consecutive_failures, st.next_retry_at), (0, None));
        // A schema pause then re-approval also clears a pending backoff.
        s.sync_note_failure("2999-01-01T00:00:00Z").unwrap();
        s.conn
            .execute(
                "UPDATE sync_state SET state = 'paused_schema_change', approved_digest = 'old'",
                [],
            )
            .unwrap();
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!((st.consecutive_failures, st.next_retry_at), (0, None));
    }

    #[test]
    fn an_idle_outbox_has_no_pending_work_and_leasing_takes_no_write_lock() {
        let s = LedgerStore::open_in_memory().unwrap();
        assert!(!s.sync_delivery_work_pending().unwrap());
        let mut a = active_store();
        assert!(!a.sync_delivery_work_pending().unwrap());
        assert!(a.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        let mut q = queued_store(1);
        assert!(q.sync_delivery_work_pending().unwrap());
        let b = q.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        // An open lease is pending work too.
        assert!(q.sync_delivery_work_pending().unwrap());
        let d = dispositions(&b, vec![SyncDisposition::Accepted]);
        q.sync_ack_batch(&b.batch_id.to_string(), &d).unwrap();
        assert!(!q.sync_delivery_work_pending().unwrap());
        // Paused: not pending (nothing is delivered), rows stay.
        let mut p = queued_store(1);
        p.sync_pause().unwrap();
        assert!(!p.sync_delivery_work_pending().unwrap());
    }

    #[test]
    fn a_resumed_lease_whose_digest_no_longer_matches_is_dead_lettered_never_sent() {
        let mut s = queued_store(2);
        let b = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        s.conn
            .execute(
                "UPDATE sync_outbox SET payload = '{\"tampered\":true}' WHERE record_id = ?1",
                [&b.records[0].record_id],
            )
            .unwrap();
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(
            s.sync_dead_letter_counts()
                .unwrap()
                .get("lease_digest_mismatch"),
            Some(&2)
        );
        assert_eq!(s.sync_state().unwrap().gap_count, 2);
    }

    #[test]
    fn a_lease_that_can_never_be_sent_is_dead_lettered_so_delivery_moves_on() {
        let mut s = queued_store(3);
        let b = s.sync_lease_batch(1, usize::MAX).unwrap().unwrap();
        s.sync_dead_letter_lease(&b.batch_id.to_string(), "request_too_large")
            .unwrap();
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
        assert_eq!(
            s.sync_dead_letter_counts()
                .unwrap()
                .get("request_too_large"),
            Some(&1)
        );
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
        let next = s.sync_lease_batch(10, usize::MAX).unwrap().unwrap();
        assert_ne!(next.batch_id, b.batch_id);
        assert_eq!(next.records.len(), 2);
    }

    // ---- schema 0.2 (ADR-0028 D10, HORO-2936 G2) -------------------------------

    use libra_governor_domain::{Confidence, DenyReason};

    /// A store that was approved under another build's digest (0.1 in the field).
    fn approved_under_an_older_digest() -> LedgerStore {
        let s = queued_store(2);
        s.conn
            .execute("UPDATE sync_state SET approved_digest = 'old'", [])
            .unwrap();
        s.conn
            .execute("UPDATE sync_outbox SET field_set_digest = 'old'", [])
            .unwrap();
        s
    }

    #[test]
    fn a_new_build_pauses_an_old_approval_before_anything_is_sent() {
        let mut s = approved_under_an_older_digest();
        assert!(s.sync_pause_if_schema_changed().unwrap());
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::PausedSchemaChange);
        assert_eq!(st.pause_reason.as_deref(), Some("schema_changed"));
        // Nothing is due or leasable while paused; the rows are kept untouched.
        assert!(s
            .sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .is_none());
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
        // Idempotent, and a plain resume cannot lift it.
        assert!(!s.sync_pause_if_schema_changed().unwrap());
        assert!(s.sync_resume().is_err());
        // Re-approval dead-letters the old rows and counts them; no backfill.
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::Active);
        assert_eq!(st.gap_count, 2);
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(
            s.sync_dead_letter_counts().unwrap().get("schema_changed"),
            Some(&2)
        );
        // Tasks closed before the approval are not uploaded afterwards.
        assert!(s.sync_lease_batch(10, usize::MAX).unwrap().is_none());
    }

    #[test]
    fn an_operator_or_delivery_pause_also_becomes_a_schema_pause() {
        for pause in [
            (|s: &mut LedgerStore| s.sync_pause())
                as fn(&mut LedgerStore) -> Result<(), LedgerError>,
            |s: &mut LedgerStore| s.sync_pause_delivery("credential_rejected"),
        ] {
            let mut s = approved_under_an_older_digest();
            pause(&mut s).unwrap();
            assert!(s.sync_pause_if_schema_changed().unwrap());
            assert_eq!(
                s.sync_state().unwrap().state,
                SyncLifecycle::PausedSchemaChange
            );
        }
    }

    #[test]
    fn a_matching_digest_or_an_unapproved_install_is_never_paused() {
        let mut s = queued_store(1);
        let before = s.sync_state().unwrap();
        assert!(!s.sync_pause_if_schema_changed().unwrap());
        assert_eq!(s.sync_state().unwrap(), before);
        for mut s in [LedgerStore::open_in_memory().unwrap(), enrolled_store()] {
            let before = s.sync_state().unwrap();
            assert!(!s.sync_pause_if_schema_changed().unwrap());
            assert_eq!(s.sync_state().unwrap(), before);
        }
    }

    #[test]
    fn a_schema_pause_never_blocks_the_ledger_writes_that_govern() {
        let mut s = approved_under_an_older_digest();
        assert!(s.sync_pause_if_schema_changed().unwrap());
        let (id, plan, c) = seed_task(&mut s);
        s.set_plan_admission(plan.id, &Admission::Admit).unwrap();
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert!(s.receipt_exists(id.id, plan.id).unwrap());
        // The close is counted as an unreported loss, never queued.
        assert_eq!(s.sync_state().unwrap().gap_count, 1);
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
    }

    fn insert_replan_rows(s: &LedgerStore, id: &TaskIdentity, triggers: &[&str], secret: &str) {
        for t in triggers {
            s.conn
                .execute(
                    "INSERT INTO replan_events (id, task_id, prior_plan_id, new_plan_id, trigger,
                                                 detail, remaining_estimate_json, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, '{}', '1970-01-01T00:00:00Z')",
                    params![
                        Uuid::new_v4().to_string(),
                        id.id.to_string(),
                        Uuid::new_v4().to_string(),
                        Uuid::new_v4().to_string(),
                        format!("\"{t}\""),
                        secret
                    ],
                )
                .unwrap();
        }
    }

    fn set_auto_count(s: &LedgerStore, id: &TaskIdentity, n: i64) {
        s.conn
            .execute(
                "INSERT INTO replan_state (task_id, auto_replan_count) VALUES (?1, ?2)",
                params![id.id.to_string(), n],
            )
            .unwrap();
    }

    fn ctx(max: Option<u32>) -> SyncReceiptContext {
        SyncReceiptContext {
            guarantee: SyncGuarantee::Unknown,
            max_auto_replans: max,
        }
    }

    #[test]
    fn the_record_carries_the_initial_verdict_and_replan_counts_but_never_text() {
        let secret = "SECRET-DETAIL-do-not-send";
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.set_plan_admission(
            plan.id,
            &Admission::Deny(vec![
                DenyReason::ExternalPolicyRejected {
                    provider_id: secret.into(),
                    reason: secret.into(),
                },
                DenyReason::ConfidenceBelowThreshold {
                    actual: Confidence::Low,
                    required: Confidence::High,
                },
            ]),
        )
        .unwrap();
        // The plan a replan produced is admitted: it must not mask the first.
        let mut later =
            ExecutionPlan::new(id.id, c.revision, None, now() + time::Duration::seconds(5));
        later.replaces = Some(plan.id);
        s.insert_plan(&later).unwrap();
        s.set_plan_admission(later.id, &Admission::Admit).unwrap();
        insert_replan_rows(
            &s,
            &id,
            &["possible_tool_loop", "tool_call_count_exceeded"],
            secret,
        );
        set_auto_count(&s, &id, 2);
        s.insert_receipt_with_sync_context(&receipt(&id, &later, &c, 10), ctx(Some(3)))
            .unwrap();
        let rec = queued(&s).remove(0);
        assert_eq!(
            rec["replan"],
            serde_json::json!({
                "count": 2,
                "by_trigger": {"possible_tool_loop": 1, "tool_call_count_exceeded": 1, "manual": 0},
                "final_state": "replanned"
            })
        );
        assert_eq!(
            rec["admission"],
            serde_json::json!({
                "verdict": "deny",
                "approval_kinds": [],
                "deny_kinds": ["confidence_below_threshold", "external_policy_rejected"]
            })
        );
        let payload = s.sync_outbox_payloads(1).unwrap().remove(0);
        assert!(!payload.contains(secret), "{payload}");
        let schema: serde_json::Value =
            serde_json::from_str(sync_record::TASK_RECORD_SCHEMA_JSON).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&rec), "{:?}", validator.validate(&rec));
    }

    #[test]
    fn a_task_at_its_replan_budget_is_escalated_and_one_that_never_replanned_is_a_known_zero() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        insert_replan_rows(&s, &id, &["possible_tool_loop"; 3], "x");
        set_auto_count(&s, &id, 3);
        s.insert_receipt_with_sync_context(&receipt(&id, &plan, &c, 10), ctx(Some(3)))
            .unwrap();
        assert_eq!(
            queued(&s)[0]["replan"]["final_state"],
            "escalated_awaiting_approval"
        );

        let (id2, plan2, c2) = seed_task(&mut s);
        s.insert_receipt_with_sync_context(&receipt(&id2, &plan2, &c2, 11), ctx(Some(3)))
            .unwrap();
        assert_eq!(
            queued(&s)[1]["replan"],
            serde_json::json!({
                "count": 0,
                "by_trigger": {"possible_tool_loop": 0, "tool_call_count_exceeded": 0, "manual": 0},
                "final_state": "stable"
            })
        );
    }

    #[test]
    fn replan_is_unknown_never_zero_without_a_budget_or_with_contradicting_facts() {
        let unknown =
            serde_json::json!({"count": null, "by_trigger": null, "final_state": "unknown"});
        // The writer did not say what the budget was.
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(queued(&s)[0]["replan"], unknown);
        // Counter and events disagree.
        let (id2, plan2, c2) = seed_task(&mut s);
        set_auto_count(&s, &id2, 2);
        s.insert_receipt_with_sync_context(&receipt(&id2, &plan2, &c2, 11), ctx(Some(3)))
            .unwrap();
        assert_eq!(queued(&s)[1]["replan"], unknown);
        // A trigger text outside the closed set is not guessed.
        let (id3, plan3, c3) = seed_task(&mut s);
        insert_replan_rows(&s, &id3, &["something_new"], "x");
        s.insert_receipt_with_sync_context(&receipt(&id3, &plan3, &c3, 12), ctx(Some(3)))
            .unwrap();
        assert_eq!(queued(&s)[2]["replan"], unknown);
    }

    #[test]
    fn admission_is_not_evaluated_without_a_stored_verdict_and_unknown_when_unreadable() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(
            queued(&s)[0]["admission"],
            serde_json::json!({"verdict": "not_evaluated", "approval_kinds": [], "deny_kinds": []})
        );
        let (id2, plan2, c2) = seed_task(&mut s);
        s.conn
            .execute(
                "UPDATE plans SET admission_json = '{not json' WHERE id = ?1",
                [plan2.id.0.to_string()],
            )
            .unwrap();
        s.insert_receipt(&receipt(&id2, &plan2, &c2, 11)).unwrap();
        assert_eq!(
            queued(&s)[1]["admission"],
            serde_json::json!({"verdict": "unknown", "approval_kinds": [], "deny_kinds": []})
        );
        let (id3, plan3, c3) = seed_task(&mut s);
        s.set_plan_admission(plan3.id, &Admission::Admit).unwrap();
        s.insert_receipt(&receipt(&id3, &plan3, &c3, 12)).unwrap();
        assert_eq!(queued(&s)[2]["admission"]["verdict"], "admit");
    }

    #[test]
    fn task_replan_admission_facts_match_the_sync_derivation_and_stay_unknown_without_a_budget() {
        let mut s = LedgerStore::open_in_memory().unwrap();
        let (id, plan, _c) = seed_task(&mut s);
        s.set_plan_admission(plan.id, &Admission::Admit).unwrap();
        insert_replan_rows(&s, &id, &["possible_tool_loop", "manual"], "x");
        set_auto_count(&s, &id, 1);
        let task = id.id.to_string();
        let (replan, admission) = s.task_replan_admission_facts(&task, Some(3));
        assert_eq!(replan.count, Some(1));
        assert_eq!(
            replan.final_state,
            sync_record::SyncReplanFinalState::Replanned
        );
        assert_eq!(admission.verdict, sync_record::SyncAdmissionVerdict::Admit);
        // No budget given: unknown, never a guessed state or a 0.
        let (unknown, _) = s.task_replan_admission_facts(&task, None);
        assert_eq!(unknown, SyncReplan::unknown());
    }

    #[test]
    fn queued_records_are_schema_0_2() {
        let mut s = active_store();
        let (id, plan, c) = seed_task(&mut s);
        s.insert_receipt(&receipt(&id, &plan, &c, 10)).unwrap();
        assert_eq!(
            queued(&s)[0]["schema_version"],
            "libra.sync.task-record/0.2"
        );
    }

    #[test]
    fn re_consent_works_right_after_an_upgrade_before_any_tick_or_receipt() {
        // Approved under another digest, state still `active` (daemon stopped).
        let mut s = approved_under_an_older_digest();
        assert_eq!(s.sync_state().unwrap().state, SyncLifecycle::Active);
        assert!(s.sync_approve(&"0".repeat(64), &approval()).is_err());
        s.sync_approve(&sync_record::field_set_digest(), &approval())
            .unwrap();
        let st = s.sync_state().unwrap();
        assert_eq!(st.state, SyncLifecycle::Active);
        assert_eq!(
            st.approved_digest.as_deref(),
            Some(sync_record::field_set_digest().as_str())
        );
        assert_eq!(st.gap_count, 2);
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(
            s.sync_dead_letter_counts().unwrap().get("schema_changed"),
            Some(&2)
        );
        // Approving again with a matching digest is still refused.
        assert!(s
            .sync_approve(&sync_record::field_set_digest(), &approval())
            .is_err());
    }
}
