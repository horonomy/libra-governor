//! Journal of the requests this installation sends to the enterprise budget
//! authority (HORO-2570): the `enterprise_budget_ops` table of migration
//! `0025`.
//!
//! The journal sits beside the local `shared_pool_reservations` rows and is
//! never read by admission arithmetic (`settled_and_active_tx` ignores it),
//! so the local path is unchanged whether or not any op row exists. Every
//! mutator opens `BEGIN IMMEDIATE`, like the rest of the shared-pool ledger.
//!
//! # What this module does not do
//!
//! It never talks to the authority. It records intent and outcome, decides
//! which transitions are legal, and finds the local rows that still owe the
//! authority a mirror op. The daemon drives the connector.

use libra_governor_domain::{SharedPoolReservation, SharedPoolReservationId};
use rusqlite::{OptionalExtension, TransactionBehavior};
use time::{Duration, OffsetDateTime};

use crate::shared_pool::{checked_i64, invalid, parse_time, rfc3339, WATERMARK_SLACK};
use crate::transaction::begin;
use crate::{
    LedgerError, LedgerStore, MeteredReserveOutcome, MeteredReserveRequest,
    SharedPoolReleaseOutcome,
};

/// First retry delay after a failed attempt.
pub const BACKOFF_BASE_SECS: i64 = 5;
/// Longest wait between attempts (15 minutes).
pub const BACKOFF_CAP_SECS: i64 = 15 * 60;

/// Delay before the next attempt once `attempts` attempts have failed:
/// `BACKOFF_BASE_SECS * 2^(attempts - 1)`, capped at [`BACKOFF_CAP_SECS`].
/// Zero failed attempts means no wait.
pub fn backoff_delay(attempts: u32) -> Duration {
    if attempts == 0 {
        return Duration::ZERO;
    }
    // 2^20 already exceeds the cap many times over; clamping the exponent
    // keeps the shift defined for any `attempts`.
    let exponent = (attempts - 1).min(20);
    let secs = BACKOFF_BASE_SECS
        .saturating_mul(1i64 << exponent)
        .min(BACKOFF_CAP_SECS);
    Duration::seconds(secs)
}

/// The instant of the next attempt, from an injected clock reading.
pub fn next_attempt_at(now: OffsetDateTime, attempts: u32) -> OffsetDateTime {
    now.checked_add(backoff_delay(attempts)).unwrap_or(now)
}

/// Settle basis the contract reserves for an expired hold that a later
/// record in its lane superseded (every authority must accept it).
pub const EXPIRY_BASIS: &str = "local_expiry";

/// Which authority operation a journal row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterpriseOpKind {
    Reserve,
    Settle,
    Release,
    Charge,
}

impl EnterpriseOpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reserve => "reserve",
            Self::Settle => "settle",
            Self::Release => "release",
            Self::Charge => "charge",
        }
    }

    fn parse(s: &str) -> Result<Self, LedgerError> {
        match s {
            "reserve" => Ok(Self::Reserve),
            "settle" => Ok(Self::Settle),
            "release" => Ok(Self::Release),
            "charge" => Ok(Self::Charge),
            _ => Err(invalid()),
        }
    }
}

/// Where a journalled request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterpriseOpState {
    /// Intent journalled; the authority's answer is not known yet.
    Pending,
    /// The answer was lost (crash, timeout). Resolved by a later lookup.
    InDoubt,
    Acked,
    Rejected,
    /// An in-doubt op settled by lookup.
    Resolved,
}

impl EnterpriseOpState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InDoubt => "in_doubt",
            Self::Acked => "acked",
            Self::Rejected => "rejected",
            Self::Resolved => "resolved",
        }
    }

    fn parse(s: &str) -> Result<Self, LedgerError> {
        match s {
            "pending" => Ok(Self::Pending),
            "in_doubt" => Ok(Self::InDoubt),
            "acked" => Ok(Self::Acked),
            "rejected" => Ok(Self::Rejected),
            "resolved" => Ok(Self::Resolved),
            _ => Err(invalid()),
        }
    }

    /// Final states never change again.
    pub fn is_final(self) -> bool {
        matches!(self, Self::Acked | Self::Rejected | Self::Resolved)
    }

    /// Legal moves between two *different* states. A reserve that went
    /// in-doubt is only ever resolved by lookup (never acked later: no turn
    /// may start on it); a mirror op may still be acked or rejected by a
    /// resend because the authority applies it idempotently.
    fn may_become(self, kind: EnterpriseOpKind, to: Self) -> bool {
        match (self, to) {
            (Self::Pending, Self::Acked | Self::Rejected | Self::InDoubt) => true,
            (Self::InDoubt, Self::Resolved) => true,
            (Self::InDoubt, Self::Acked | Self::Rejected) => kind != EnterpriseOpKind::Reserve,
            _ => false,
        }
    }
}

/// One `enterprise_budget_ops` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnterpriseOp {
    pub request_id: String,
    pub installation_id: String,
    pub kind: EnterpriseOpKind,
    pub reservation_id: Option<SharedPoolReservationId>,
    pub amount: u64,
    pub state: EnterpriseOpState,
    pub attempts: u32,
    pub next_attempt_at: Option<OffsetDateTime>,
    pub last_error_code: Option<String>,
    pub authority_version: Option<i64>,
    /// Settle ops only: the sequence the authority applies this settle by.
    pub seq: Option<u32>,
    /// [`EXPIRY_BASIS`] for a superseded-expiry settle, otherwise `None`.
    pub basis: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// Errors from the enterprise op journal.
#[derive(Debug, thiserror::Error)]
pub enum EnterpriseOpError {
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error("no enterprise op {0:?}")]
    NotFound(String),
    #[error("illegal enterprise op transition {from:?} -> {to:?}")]
    IllegalTransition {
        from: EnterpriseOpState,
        to: EnterpriseOpState,
    },
    #[error("enterprise op is already final ({0:?})")]
    AlreadyFinal(EnterpriseOpState),
    /// The request id is already journalled for a different op.
    #[error("request id already journalled for a different op")]
    RequestIdConflict,
    /// The hold already has an op of this kind (a uniqueness index fired).
    #[error("the hold already has an op of this kind")]
    DuplicateOp,
    /// A non-final op of this kind exists for the hold with another amount.
    #[error("a pending op for this hold carries a different amount")]
    OpAmountConflict,
    /// A `reserve` row is only created together with its local hold.
    #[error("a reserve op is journalled only by the atomic reserve")]
    ReserveIsNotMirrored,
}

impl From<rusqlite::Error> for EnterpriseOpError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Ledger(LedgerError::Sqlite(e))
    }
}

/// Result of [`LedgerStore::reserve_shared_with_enterprise_op`].
#[derive(Debug, Clone, PartialEq)]
pub enum EnterpriseReserveOutcome {
    /// A new local hold was granted and its `reserve` op journalled
    /// `pending`, in one transaction.
    Granted {
        reservation: Box<SharedPoolReservation>,
        op: Box<EnterpriseOp>,
    },
    /// The local reserve did not grant a new hold (denied, replay of a live
    /// hold, ...). Nothing was journalled.
    NotGranted(MeteredReserveOutcome),
}

/// Extra facts recorded with a transition.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpDetail<'a> {
    /// Error code from the authority or connector (never raw payload).
    pub error_code: Option<&'a str>,
    /// Authority balance version; the stored value only ever grows.
    pub authority_version: Option<i64>,
}

/// A mirror op (`settle`, `release`, `charge`) to journal.
#[derive(Debug, Clone, Copy)]
pub struct NewMirrorOp<'a> {
    /// Journal key. Distinct from the reserve op's id even for a settle of
    /// that reserve; the authority-facing id is
    /// [`MirrorBacklogItem::reserve_request_id`] for settle/release.
    pub request_id: &'a str,
    pub installation_id: &'a str,
    pub kind: EnterpriseOpKind,
    pub reservation_id: SharedPoolReservationId,
    pub amount: u64,
    /// [`EXPIRY_BASIS`] for the settle of a superseded expired hold.
    pub basis: Option<&'a str>,
}

/// One op turned from `pending` to `in_doubt` by start-up recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveredOp {
    pub request_id: String,
    pub kind: EnterpriseOpKind,
    pub reservation_id: Option<SharedPoolReservationId>,
    /// The local hold was still active and was released in the same
    /// transaction.
    pub released_local_hold: bool,
}

/// A final local row that still owes the authority a mirror op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorBacklogItem {
    /// `Settle`, `Release` or `Charge`.
    pub kind: EnterpriseOpKind,
    pub reservation_id: SharedPoolReservationId,
    /// The acked reserve op's request id (settle and release only).
    pub reserve_request_id: Option<String>,
    /// Settled amount (settle, charge); the hold amount for release.
    pub amount: u64,
    pub usage_known: Option<bool>,
    /// The mirror op row, when one was already journalled (a retry).
    pub op: Option<EnterpriseOp>,
    /// Settle only: the sequence to send (the journalled op's, else the next
    /// one [`LedgerStore::ensure_enterprise_mirror_op`] will allocate).
    pub seq: Option<u32>,
    /// [`EXPIRY_BASIS`] for the settle of a superseded expired hold.
    pub basis: Option<&'static str>,
}

/// What an installation id still owes the authority, or what abandoning it
/// resolved: ops (and backlog items not yet journalled) with their amounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbandonedOps {
    pub count: u64,
    pub amount: u64,
}

/// `last_error_code` of an op resolved by
/// [`LedgerStore::abandon_enterprise_installation`].
pub const ABANDONED_CLONE_CODE: &str = "abandoned_clone";

/// Expired-unsettled holds the reconciler classified as orphan: no op is
/// sent, the authority's provisional charge stays. For status and doctor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OrphanExpiries {
    pub count: u64,
    /// Seconds since the oldest orphan hold expired.
    pub oldest_age_secs: Option<i64>,
    /// Sum of the orphan holds' amounts (what the authority still counts).
    pub amount: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpiryClass {
    /// A later acked record in the lane re-measured the hold's usage.
    Superseded,
    /// A later record could still carry it but is not acked yet.
    Waiting,
    /// Nothing carries it; send nothing.
    Orphan,
}

#[allow(clippy::type_complexity)]
type RawOp = (
    String,         // request_id
    String,         // installation_id
    String,         // op
    Option<String>, // reservation_id
    i64,            // amount
    String,         // state
    i64,            // attempts
    Option<String>, // next_attempt_at
    Option<String>, // last_error_code
    Option<i64>,    // authority_version
    Option<i64>,    // seq
    Option<String>, // basis
    String,         // created_at
    String,         // updated_at
);

const OP_COLUMNS: &str = "request_id, installation_id, op, reservation_id, amount, state, attempts,
     next_attempt_at, last_error_code, authority_version, seq, basis, created_at, updated_at";

fn read_raw_op(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawOp> {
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
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
    ))
}

fn parse_reservation_id(s: &str) -> Result<SharedPoolReservationId, LedgerError> {
    uuid::Uuid::parse_str(s)
        .map(SharedPoolReservationId)
        .map_err(|_| invalid())
}

fn op_from_raw(raw: RawOp) -> Result<EnterpriseOp, LedgerError> {
    let (
        request_id,
        installation_id,
        kind,
        reservation_id,
        amount,
        state,
        attempts,
        next_attempt_at,
        last_error_code,
        authority_version,
        seq,
        basis,
        created_at,
        updated_at,
    ) = raw;
    Ok(EnterpriseOp {
        request_id,
        installation_id,
        kind: EnterpriseOpKind::parse(&kind)?,
        reservation_id: reservation_id
            .as_deref()
            .map(parse_reservation_id)
            .transpose()?,
        amount: u64::try_from(amount).map_err(|_| invalid())?,
        state: EnterpriseOpState::parse(&state)?,
        attempts: u32::try_from(attempts).map_err(|_| invalid())?,
        next_attempt_at: next_attempt_at.as_deref().map(parse_time).transpose()?,
        last_error_code,
        authority_version,
        seq: seq
            .map(|n| u32::try_from(n).map_err(|_| invalid()))
            .transpose()?,
        basis,
        created_at: parse_time(&created_at)?,
        updated_at: parse_time(&updated_at)?,
    })
}

fn get_op_tx(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<Option<EnterpriseOp>, LedgerError> {
    let raw = conn
        .query_row(
            &format!("SELECT {OP_COLUMNS} FROM enterprise_budget_ops WHERE request_id = ?1"),
            [request_id],
            read_raw_op,
        )
        .optional()?;
    raw.map(op_from_raw).transpose()
}

fn insert_op_tx(
    conn: &rusqlite::Connection,
    op: &NewMirrorOp<'_>,
    seq: Option<i64>,
    state: EnterpriseOpState,
    now: OffsetDateTime,
    ignore_conflict: bool,
) -> Result<usize, EnterpriseOpError> {
    let verb = if ignore_conflict {
        "INSERT OR IGNORE"
    } else {
        "INSERT"
    };
    let now_text = rfc3339(now)?;
    let inserted = conn.execute(
        &format!(
            "{verb} INTO enterprise_budget_ops (
                request_id, installation_id, op, reservation_id, amount, state, attempts,
                next_attempt_at, last_error_code, authority_version, seq, basis,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, NULL, NULL, NULL, ?8, ?9, ?7, ?7)"
        ),
        rusqlite::params![
            op.request_id,
            op.installation_id,
            op.kind.as_str(),
            op.reservation_id.0.to_string(),
            checked_i64(op.amount)?,
            state.as_str(),
            now_text,
            seq,
            op.basis,
        ],
    );
    match inserted {
        Ok(n) => Ok(n),
        // Only the two uniqueness violations are conflicts; a CHECK or any
        // other failure stays the raw SQLite error.
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY =>
        {
            Err(EnterpriseOpError::RequestIdConflict)
        }
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            Err(EnterpriseOpError::DuplicateOp)
        }
        Err(e) => Err(e.into()),
    }
}

/// Tags every post-hoc charge row that has no `charge` op and is not in the
/// baseline, while enterprise mode is in force. No clock is involved, so a
/// row whose `created_at` is earlier than anything already scanned is still
/// tagged. Returns the number of rows tagged.
fn tag_charges_tx(
    conn: &rusqlite::Connection,
    installation_id: &str,
    now: OffsetDateTime,
) -> Result<usize, EnterpriseOpError> {
    let enabled: Option<bool> = conn
        .query_row(
            "SELECT enabled FROM enterprise_charge_scan WHERE installation_id = ?1",
            [installation_id],
            |row| row.get(0),
        )
        .optional()?;
    if enabled != Some(true) {
        return Ok(0);
    }
    let candidates: Vec<(String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT r.id, COALESCE(r.settled_amount, 0)
             FROM shared_pool_reservations r
             WHERE r.is_charge = 1 AND r.state = 'settled'
               AND NOT EXISTS (SELECT 1 FROM enterprise_budget_ops m
                               WHERE m.reservation_id = r.id AND m.op = 'charge')
               AND NOT EXISTS (SELECT 1 FROM enterprise_charge_baseline b
                               WHERE b.reservation_id = r.id)
             ORDER BY r.created_at, r.id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut tagged = 0;
    for (id, amount) in candidates {
        // The contract keys a charge by a random UUID recorded here; the
        // `NOT EXISTS` above (and the one-charge-per-hold index) keep
        // tagging idempotent.
        let request_id = uuid::Uuid::new_v4().to_string();
        tagged += insert_op_tx(
            conn,
            &NewMirrorOp {
                request_id: &request_id,
                installation_id,
                kind: EnterpriseOpKind::Charge,
                reservation_id: parse_reservation_id(&id)?,
                amount: u64::try_from(amount).map_err(|_| invalid())?,
                basis: None,
            },
            None,
            EnterpriseOpState::Pending,
            now,
            true,
        )?;
    }
    Ok(tagged)
}

struct ExpiredHold {
    id: SharedPoolReservationId,
    pool_id: String,
    principal: String,
    session: String,
    agent: Option<String>,
    executor_kind: String,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    amount: u64,
    reserve_request_id: String,
    /// The hold's superseded-expiry settle op, if journalled and not final.
    expiry_op: Option<String>,
}

/// State of a record's real (non-expiry) op of one kind, if journalled.
fn carrier_op_state(
    conn: &rusqlite::Connection,
    reservation_id: &str,
    op: &str,
    installation_id: &str,
) -> Result<Option<EnterpriseOpState>, LedgerError> {
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM enterprise_budget_ops
             WHERE reservation_id = ?1 AND op = ?2 AND installation_id = ?3 AND basis IS NULL
             ORDER BY COALESCE(seq, 0) DESC, created_at DESC LIMIT 1",
            rusqlite::params![reservation_id, op, installation_id],
            |row| row.get(0),
        )
        .optional()?;
    state.as_deref().map(EnterpriseOpState::parse).transpose()
}

/// The next settle sequence for a hold (the per-hold counter).
fn next_seq(
    conn: &rusqlite::Connection,
    reservation_id: SharedPoolReservationId,
) -> Result<u32, LedgerError> {
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM enterprise_budget_ops WHERE reservation_id = ?1",
        [reservation_id.0.to_string()],
        |row| row.get(0),
    )?;
    u32::try_from(next).map_err(|_| invalid())
}

/// The newest op of one kind and basis for a hold (highest seq).
fn latest_op_tx(
    conn: &rusqlite::Connection,
    reservation_id: SharedPoolReservationId,
    kind: EnterpriseOpKind,
    basis: Option<&str>,
) -> Result<Option<EnterpriseOp>, LedgerError> {
    let raw = conn
        .query_row(
            &format!(
                "SELECT {OP_COLUMNS} FROM enterprise_budget_ops
                 WHERE reservation_id = ?1 AND op = ?2 AND basis IS ?3
                 ORDER BY COALESCE(seq, 0) DESC, created_at DESC LIMIT 1"
            ),
            rusqlite::params![reservation_id.0.to_string(), kind.as_str(), basis],
            read_raw_op,
        )
        .optional()?;
    raw.map(op_from_raw).transpose()
}

/// At most `limit` items, taken round-robin across the four kinds (real
/// settle, release, expiry settle, charge) so a large backlog of one kind
/// cannot starve the others. Order within a kind is preserved.
fn take_fairly(items: Vec<MirrorBacklogItem>, limit: usize) -> Vec<MirrorBacklogItem> {
    let mut buckets: [std::collections::VecDeque<MirrorBacklogItem>; 4] = Default::default();
    for item in items {
        let bucket = match (item.kind, item.basis) {
            (_, Some(_)) => 2,
            (EnterpriseOpKind::Settle, None) => 0,
            (EnterpriseOpKind::Release, None) => 1,
            _ => 3,
        };
        buckets[bucket].push_back(item);
    }
    let mut out = Vec::new();
    while out.len() < limit && buckets.iter().any(|b| !b.is_empty()) {
        for bucket in &mut buckets {
            if out.len() < limit {
                out.extend(bucket.pop_front());
            }
        }
    }
    out
}

fn due(op: &Option<EnterpriseOp>, now: OffsetDateTime) -> bool {
    match op {
        None => true,
        Some(op) => {
            matches!(
                op.state,
                EnterpriseOpState::Pending | EnterpriseOpState::InDoubt
            ) && op.next_attempt_at.is_none_or(|at| at <= now)
        }
    }
}

impl LedgerStore {
    /// Reserves local capacity for a prompt (exactly
    /// [`Self::reserve_shared_metered_for_prompt`]) and, when that grants a
    /// new hold, journals its `reserve` op as `pending` in the same
    /// transaction. Either both commit or neither does, so a granted hold
    /// without an op row cannot exist.
    ///
    /// A request id that is already journalled aborts the whole call (the
    /// grant rolls back with it).
    pub fn reserve_shared_with_enterprise_op(
        &mut self,
        req: MeteredReserveRequest<'_>,
        prompt_id: Option<&str>,
        installation_id: &str,
        request_id: &str,
    ) -> Result<EnterpriseReserveOutcome, EnterpriseOpError> {
        let now = req.base.now;
        self.with_immediate_transaction(|store| {
            let outcome = match prompt_id {
                Some(prompt) => store.reserve_shared_metered_recording_prompt(req, prompt)?,
                None => store.reserve_shared_metered(req)?,
            };
            match outcome {
                MeteredReserveOutcome::Granted(reservation) => {
                    insert_op_tx(
                        &store.conn,
                        &NewMirrorOp {
                            request_id,
                            installation_id,
                            kind: EnterpriseOpKind::Reserve,
                            reservation_id: reservation.id,
                            amount: reservation.amount,
                            basis: None,
                        },
                        None,
                        EnterpriseOpState::Pending,
                        now,
                        false,
                    )?;
                    let op = get_op_tx(&store.conn, request_id)?
                        .expect("op row just inserted in this same transaction");
                    Ok(EnterpriseReserveOutcome::Granted {
                        reservation,
                        op: Box::new(op),
                    })
                }
                other => Ok(EnterpriseReserveOutcome::NotGranted(other)),
            }
        })
    }

    /// Reads one op by request id.
    pub fn enterprise_op(&self, request_id: &str) -> Result<Option<EnterpriseOp>, LedgerError> {
        get_op_tx(&self.conn, request_id)
    }

    /// The `reserve` op journalled for a hold, if any. A hold is only safe
    /// to renew or report as admitted when this op is `acked`.
    pub fn enterprise_reserve_op_for(
        &self,
        reservation: SharedPoolReservationId,
    ) -> Result<Option<EnterpriseOp>, LedgerError> {
        let raw = self
            .conn
            .query_row(
                &format!(
                    "SELECT {OP_COLUMNS} FROM enterprise_budget_ops
                     WHERE reservation_id = ?1 AND op = 'reserve'"
                ),
                [reservation.0.to_string()],
                read_raw_op,
            )
            .optional()?;
        raw.map(op_from_raw).transpose()
    }

    /// Moves an op to `to`. Idempotent: asking for the state the op is
    /// already in changes nothing. A final state never changes, and moves the
    /// state machine does not allow are refused. The op is due immediately
    /// afterwards (`next_attempt_at` cleared).
    pub fn transition_enterprise_op(
        &mut self,
        request_id: &str,
        to: EnterpriseOpState,
        now: OffsetDateTime,
        detail: OpDetail<'_>,
    ) -> Result<EnterpriseOp, EnterpriseOpError> {
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        let op = get_op_tx(&tx, request_id)?
            .ok_or_else(|| EnterpriseOpError::NotFound(request_id.to_string()))?;
        if op.state == to {
            tx.commit().map_err(LedgerError::from)?;
            return Ok(op);
        }
        if !op.state.may_become(op.kind, to) {
            tx.commit().map_err(LedgerError::from)?;
            return Err(EnterpriseOpError::IllegalTransition { from: op.state, to });
        }
        tx.execute(
            "UPDATE enterprise_budget_ops
             SET state = ?1, updated_at = ?2, next_attempt_at = NULL,
                 last_error_code = COALESCE(?3, last_error_code),
                 authority_version = MAX(COALESCE(authority_version, ?4), COALESCE(?4, authority_version))
             WHERE request_id = ?5 AND state = ?6",
            rusqlite::params![
                to.as_str(),
                rfc3339(now)?,
                detail.error_code,
                detail.authority_version,
                request_id,
                op.state.as_str(),
            ],
        )?;
        let updated = get_op_tx(&tx, request_id)?.expect("op row exists in this transaction");
        tx.commit().map_err(LedgerError::from)?;
        Ok(updated)
    }

    /// Records one failed attempt: `attempts + 1`, the error code, and the
    /// next attempt time per [`backoff_delay`]. Refused for a final op.
    pub fn record_enterprise_op_failure(
        &mut self,
        request_id: &str,
        error_code: &str,
        now: OffsetDateTime,
    ) -> Result<EnterpriseOp, EnterpriseOpError> {
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        let op = get_op_tx(&tx, request_id)?
            .ok_or_else(|| EnterpriseOpError::NotFound(request_id.to_string()))?;
        if op.state.is_final() {
            tx.commit().map_err(LedgerError::from)?;
            return Err(EnterpriseOpError::AlreadyFinal(op.state));
        }
        let attempts = op.attempts.saturating_add(1);
        tx.execute(
            "UPDATE enterprise_budget_ops
             SET attempts = ?1, next_attempt_at = ?2, last_error_code = ?3, updated_at = ?4
             WHERE request_id = ?5 AND state = ?6",
            rusqlite::params![
                i64::from(attempts),
                rfc3339(next_attempt_at(now, attempts))?,
                error_code,
                rfc3339(now)?,
                request_id,
                op.state.as_str(),
            ],
        )?;
        let updated = get_op_tx(&tx, request_id)?.expect("op row exists in this transaction");
        tx.commit().map_err(LedgerError::from)?;
        Ok(updated)
    }

    /// Start-up recovery: every `pending` op becomes `in_doubt`, and a
    /// `reserve` op's still-active local hold is released (with the prompts
    /// it accepted forgotten) in the same transaction. A turn can therefore
    /// never run on a reserve the authority has not confirmed. A second call
    /// finds nothing left to do.
    pub fn recover_pending_enterprise_ops(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<Vec<RecoveredOp>, EnterpriseOpError> {
        self.with_immediate_transaction(|store| {
            let pending: Vec<EnterpriseOp> = {
                let mut stmt = store.conn.prepare(&format!(
                    "SELECT {OP_COLUMNS} FROM enterprise_budget_ops
                     WHERE state = 'pending' ORDER BY created_at, request_id"
                ))?;
                let raws = stmt
                    .query_map([], read_raw_op)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                raws.into_iter()
                    .map(op_from_raw)
                    .collect::<Result<_, _>>()?
            };
            let mut recovered = Vec::with_capacity(pending.len());
            for op in pending {
                store.conn.execute(
                    "UPDATE enterprise_budget_ops
                     SET state = 'in_doubt', next_attempt_at = NULL, updated_at = ?1
                     WHERE request_id = ?2 AND state = 'pending'",
                    rusqlite::params![rfc3339(now)?, op.request_id],
                )?;
                let mut released_local_hold = false;
                if let (EnterpriseOpKind::Reserve, Some(id)) = (op.kind, op.reservation_id) {
                    released_local_hold = matches!(
                        store.release_and_forget_unstarted_shared(id, now)?,
                        SharedPoolReleaseOutcome::Released(_)
                    );
                }
                recovered.push(RecoveredOp {
                    request_id: op.request_id,
                    kind: op.kind,
                    reservation_id: op.reservation_id,
                    released_local_hold,
                });
            }
            Ok::<_, EnterpriseOpError>(recovered)
        })
    }

    /// Journals a mirror op `pending`, or returns the op already journalled.
    ///
    /// - The same `request_id` is a replay: the existing op comes back, unless
    ///   its kind, hold, installation, basis or amount differ
    ///   ([`EnterpriseOpError::RequestIdConflict`]).
    /// - A hold has at most one `release`, one `charge`, and one settle per
    ///   basis and amount: a retry with a **fresh** request id returns the
    ///   existing op (whatever its state, a rejected one stays rejected)
    ///   instead of creating a second one.
    /// - A settle takes a new `seq` only as an **amend**: the latest settle
    ///   of that basis is `acked` with a different amount. A different amount
    ///   while that settle is still unfinished is
    ///   [`EnterpriseOpError::OpAmountConflict`].
    pub fn ensure_enterprise_mirror_op(
        &mut self,
        new: NewMirrorOp<'_>,
        now: OffsetDateTime,
    ) -> Result<EnterpriseOp, EnterpriseOpError> {
        if new.kind == EnterpriseOpKind::Reserve {
            return Err(EnterpriseOpError::ReserveIsNotMirrored);
        }
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        if let Some(op) = get_op_tx(&tx, new.request_id)? {
            tx.commit().map_err(LedgerError::from)?;
            if op.kind != new.kind
                || op.reservation_id != Some(new.reservation_id)
                || op.installation_id != new.installation_id
                || op.basis.as_deref() != new.basis
                || op.amount != new.amount
            {
                return Err(EnterpriseOpError::RequestIdConflict);
            }
            return Ok(op);
        }
        if let Some(existing) = latest_op_tx(&tx, new.reservation_id, new.kind, new.basis)? {
            match (new.kind, existing.state) {
                (EnterpriseOpKind::Settle, EnterpriseOpState::Acked)
                    if existing.amount != new.amount => {}
                (EnterpriseOpKind::Settle, state)
                    if !state.is_final() && existing.amount != new.amount =>
                {
                    tx.commit().map_err(LedgerError::from)?;
                    return Err(EnterpriseOpError::OpAmountConflict);
                }
                _ => {
                    tx.commit().map_err(LedgerError::from)?;
                    return Ok(existing);
                }
            }
        }
        let seq = if new.kind == EnterpriseOpKind::Settle {
            // The per-hold settle counter: next free sequence, allocated in
            // the same transaction that journals the op.
            Some(tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM enterprise_budget_ops
                 WHERE reservation_id = ?1",
                [new.reservation_id.0.to_string()],
                |row| row.get::<_, i64>(0),
            )?)
        } else {
            None
        };
        insert_op_tx(&tx, &new, seq, EnterpriseOpState::Pending, now, false)?;
        let op = get_op_tx(&tx, new.request_id)?.expect("op row exists in this transaction");
        tx.commit().map_err(LedgerError::from)?;
        Ok(op)
    }

    /// Final local rows that still owe the authority a mirror op and are due
    /// for an attempt, oldest first within each kind, at most `limit`:
    ///
    /// - a settled hold whose reserve op is `acked`, with no final real
    ///   `settle` (`seq` is the next one, or the journalled retry's);
    /// - a hold released after its reserve was `acked`, with no acked
    ///   `release`;
    /// - an expired-unsettled hold classified **superseded** (see
    ///   [`Self::enterprise_orphan_expiries`] for the other class):
    ///   `settle(actual = 0, usage_known = false, basis = local_expiry)`;
    /// - a post-hoc charge row tagged by a `charge` op, not yet acked.
    ///
    /// An orphan expiry sends nothing, and a row booked while enterprise
    /// mode was off has no op, so neither is ever listed. Classification is
    /// re-evaluated on every call. A mirror op that is final is not retried,
    /// and one still backing off is skipped until its time.
    pub fn enterprise_mirror_backlog(
        &self,
        installation_id: &str,
        now: OffsetDateTime,
        limit: usize,
    ) -> Result<Vec<MirrorBacklogItem>, LedgerError> {
        let mut items = Vec::new();
        for (kind, hold_state) in [
            (EnterpriseOpKind::Settle, "settled"),
            (EnterpriseOpKind::Release, "released"),
        ] {
            let mut stmt = self.conn.prepare(
                "SELECT r.id, COALESCE(r.settled_amount, r.amount), r.usage_known,
                        ro.request_id, m.request_id
                 FROM shared_pool_reservations r
                 JOIN enterprise_budget_ops ro
                   ON ro.reservation_id = r.id AND ro.op = 'reserve' AND ro.state = 'acked'
                  AND ro.installation_id = ?1
                 LEFT JOIN enterprise_budget_ops m
                   ON m.request_id = (
                        SELECT m2.request_id FROM enterprise_budget_ops m2
                        WHERE m2.reservation_id = r.id AND m2.op = ?2 AND m2.basis IS NULL
                        ORDER BY COALESCE(m2.seq, 0) DESC, m2.created_at DESC LIMIT 1)
                 WHERE r.is_charge = 0 AND r.state = ?3
                   AND (m.request_id IS NULL OR m.state IN ('pending', 'in_doubt'))
                 ORDER BY r.created_at, r.id",
            )?;
            let rows = stmt
                .query_map(
                    rusqlite::params![installation_id, kind.as_str(), hold_state],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<bool>>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (id, amount, usage_known, reserve_request_id, mirror_id) in rows {
                let op = mirror_id
                    .as_deref()
                    .map(|rid| get_op_tx(&self.conn, rid))
                    .transpose()?
                    .flatten();
                if !due(&op, now) {
                    continue;
                }
                let reservation_id = parse_reservation_id(&id)?;
                let seq = if kind == EnterpriseOpKind::Settle {
                    Some(match op.as_ref().and_then(|o| o.seq) {
                        Some(seq) => seq,
                        None => next_seq(&self.conn, reservation_id)?,
                    })
                } else {
                    None
                };
                items.push(MirrorBacklogItem {
                    kind,
                    reservation_id,
                    reserve_request_id: Some(reserve_request_id),
                    amount: u64::try_from(amount).map_err(|_| invalid())?,
                    usage_known,
                    op,
                    seq,
                    basis: None,
                });
            }
        }

        for hold in self.expired_holds(installation_id)? {
            let op = match &hold.expiry_op {
                Some(rid) => get_op_tx(&self.conn, rid)?,
                None => None,
            };
            if !due(&op, now)
                || self.classify_expiry(&hold, installation_id)? != ExpiryClass::Superseded
            {
                continue;
            }
            let seq = match op.as_ref().and_then(|o| o.seq) {
                Some(seq) => seq,
                None => next_seq(&self.conn, hold.id)?,
            };
            items.push(MirrorBacklogItem {
                kind: EnterpriseOpKind::Settle,
                reservation_id: hold.id,
                reserve_request_id: Some(hold.reserve_request_id),
                amount: 0,
                usage_known: Some(false),
                op,
                seq: Some(seq),
                basis: Some(EXPIRY_BASIS),
            });
        }

        let mut stmt = self.conn.prepare(
            "SELECT r.id, COALESCE(r.settled_amount, 0), r.usage_known, m.request_id
             FROM enterprise_budget_ops m
             JOIN shared_pool_reservations r ON r.id = m.reservation_id
             WHERE m.op = 'charge' AND m.installation_id = ?1
               AND m.state IN ('pending', 'in_doubt')
               AND r.is_charge = 1 AND r.state = 'settled'
             ORDER BY r.created_at, r.id",
        )?;
        let rows = stmt
            .query_map([installation_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<bool>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, amount, usage_known, op_id) in rows {
            let op = get_op_tx(&self.conn, &op_id)?;
            if !due(&op, now) {
                continue;
            }
            items.push(MirrorBacklogItem {
                kind: EnterpriseOpKind::Charge,
                reservation_id: parse_reservation_id(&id)?,
                reserve_request_id: None,
                amount: u64::try_from(amount).map_err(|_| invalid())?,
                usage_known,
                op,
                seq: None,
                basis: None,
            });
        }
        Ok(take_fairly(items, limit))
    }

    /// Orphan expiries: expired-unsettled holds whose reserve the authority
    /// acked and that no later acked record in their lane re-measured. No op
    /// is sent for them, so the authority keeps its provisional full-hold
    /// charge; this is what status and doctor report. A hold still waiting
    /// on an unacked carrier is not counted. Re-evaluated on every call.
    pub fn enterprise_orphan_expiries(
        &self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<OrphanExpiries, LedgerError> {
        let mut out = OrphanExpiries::default();
        for hold in self.expired_holds(installation_id)? {
            if hold.expiry_op.is_some()
                || self.classify_expiry(&hold, installation_id)? != ExpiryClass::Orphan
            {
                continue;
            }
            out.count += 1;
            out.amount = out.amount.saturating_add(hold.amount);
            let age = (now - hold.expires_at).whole_seconds().max(0);
            out.oldest_age_secs = Some(out.oldest_age_secs.map_or(age, |a| a.max(age)));
        }
        Ok(out)
    }

    /// Expired, never-settled holds of this installation whose reserve op is
    /// acked and whose superseded-expiry settle (if any) is not final.
    fn expired_holds(&self, installation_id: &str) -> Result<Vec<ExpiredHold>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT r.id, r.principal_id, r.session_id, r.agent_id,
                    COALESCE(r.executor_kind, 'unattributed'), r.created_at, r.expires_at,
                    r.amount, ro.request_id, m.request_id, r.pool_id
             FROM shared_pool_reservations r
             JOIN enterprise_budget_ops ro
               ON ro.reservation_id = r.id AND ro.op = 'reserve' AND ro.state = 'acked'
              AND ro.installation_id = ?1
             LEFT JOIN enterprise_budget_ops m
               ON m.request_id = (
                    SELECT m2.request_id FROM enterprise_budget_ops m2
                    WHERE m2.reservation_id = r.id AND m2.op = 'settle' AND m2.basis = ?2
                    ORDER BY COALESCE(m2.seq, 0) DESC, m2.created_at DESC LIMIT 1)
             WHERE r.is_charge = 0 AND r.state = 'expired'
               AND (m.request_id IS NULL OR m.state IN ('pending', 'in_doubt'))
             ORDER BY r.created_at, r.id",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![installation_id, EXPIRY_BASIS], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, String>(10)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(
                |(id, principal, session, agent, kind, created, expires, amount, rid, m, pool)| {
                    Ok(ExpiredHold {
                        id: parse_reservation_id(&id)?,
                        pool_id: pool,
                        principal,
                        session,
                        agent,
                        executor_kind: kind,
                        created_at: parse_time(&created)?,
                        expires_at: parse_time(&expires)?,
                        amount: u64::try_from(amount).map_err(|_| invalid())?,
                        reserve_request_id: rid,
                        expiry_op: m,
                    })
                },
            )
            .collect()
    }

    /// Superseded when a later final record in the hold's own lane counted
    /// the hold's usage: it started after the hold, carries measured usage,
    /// its measured window starts at or before the hold's start, and its own
    /// mirror op is acked. Waiting while such a record's op is not acked yet;
    /// orphan when none exists (a rejected or unmirrored record is not a
    /// carrier).
    ///
    /// The lane and its watermarks are read exactly as
    /// [`Self::shared_lane_watermark`] reads them (same pool prefix, all
    /// settled rows including gateway and charge rows, a mark far ahead of
    /// its own row ignored). A row that settled at or before the carrier, or
    /// at the same instant (their order is unknowable), counts toward its
    /// window. If any such row after the hold started carries an id-only mark
    /// the window start cannot be computed, so the carrier is not trusted:
    /// the hold stays an orphan, the over-counting direction.
    fn classify_expiry(
        &self,
        hold: &ExpiredHold,
        installation_id: &str,
    ) -> Result<ExpiryClass, LedgerError> {
        struct LaneRow {
            id: String,
            is_charge: bool,
            created: OffsetDateTime,
            settled: OffsetDateTime,
            usage_known: Option<bool>,
            watermark: Option<OffsetDateTime>,
            id_only_mark: bool,
            /// A turn hold (not a charge row, not a gateway row): the rows
            /// the daemon's `lane_window` falls back to by settle time.
            plain_hold: bool,
        }
        // The pool prefix the daemon passes to the watermark read: everything
        // up to and including the last '/' of the hold's pool id.
        let pool_prefix = match hold.pool_id.rfind('/') {
            Some(i) => &hold.pool_id[..=i],
            None => hold.pool_id.as_str(),
        };
        let mut stmt = self.conn.prepare(
            "SELECT id, is_charge, created_at, settled_at, usage_known, watermark_ts,
                    watermark_message_ids, COALESCE(charge_source, '') = 'gateway'
             FROM shared_pool_reservations
             WHERE principal_id = ?1 AND session_id = ?2 AND agent_id IS ?3
               AND COALESCE(executor_kind, 'unattributed') = ?4
               AND substr(pool_id, 1, length(?5)) = ?5
               AND state = 'settled'",
        )?;
        let raw = stmt
            .query_map(
                rusqlite::params![
                    hold.principal,
                    hold.session,
                    hold.agent,
                    hold.executor_kind,
                    pool_prefix
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<bool>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, bool>(7)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut lane = Vec::with_capacity(raw.len());
        for (id, is_charge, created, settled, usage_known, mark_ts, mark_ids, gateway) in raw {
            let created = parse_time(&created)?;
            let settled = settled
                .as_deref()
                .map(parse_time)
                .transpose()?
                .unwrap_or(created);
            let mark_ts = mark_ts.as_deref().map(parse_time).transpose()?;
            // A mark far ahead of its own row's settle time is poisoned and
            // ignored whole, as `shared_lane_watermark` does.
            let poisoned = mark_ts.is_some_and(|at| at > settled + WATERMARK_SLACK);
            lane.push(LaneRow {
                id,
                is_charge,
                created,
                settled,
                usage_known,
                watermark: mark_ts.filter(|_| !poisoned),
                id_only_mark: !poisoned && mark_ts.is_none() && mark_ids.is_some(),
                plain_hold: !is_charge && !gateway,
            });
        }

        let mut waiting = false;
        for carrier in &lane {
            if carrier.created <= hold.created_at || carrier.usage_known != Some(true) {
                continue;
            }
            let before: Vec<&LaneRow> = lane
                .iter()
                .filter(|r| r.id != carrier.id && r.settled <= carrier.settled)
                .collect();
            if before
                .iter()
                .any(|r| r.id_only_mark && r.settled >= hold.created_at)
            {
                continue;
            }
            // The daemon's `lane_window`: the newest timestamp mark, else the
            // settle time of the latest settled turn hold, else (no such row)
            // the lane's oldest hold, which is never after this hold.
            let window_start = before.iter().filter_map(|r| r.watermark).max().or_else(|| {
                before
                    .iter()
                    .filter(|r| r.plain_hold)
                    .map(|r| r.settled)
                    .max()
            });
            if window_start.is_some_and(|start| start > hold.created_at) {
                continue;
            }
            let state = if carrier.is_charge {
                carrier_op_state(&self.conn, &carrier.id, "charge", installation_id)?
            } else if carrier_op_state(&self.conn, &carrier.id, "reserve", installation_id)?
                == Some(EnterpriseOpState::Acked)
            {
                // Settled hold: its spend reaches the authority via its settle.
                match carrier_op_state(&self.conn, &carrier.id, "settle", installation_id)? {
                    None => Some(EnterpriseOpState::Pending),
                    other => other,
                }
            } else {
                None
            };
            match state {
                Some(EnterpriseOpState::Acked) => return Ok(ExpiryClass::Superseded),
                Some(EnterpriseOpState::Pending | EnterpriseOpState::InDoubt) => waiting = true,
                _ => {}
            }
        }
        Ok(if waiting {
            ExpiryClass::Waiting
        } else {
            ExpiryClass::Orphan
        })
    }

    /// Resolves expiry settles stranded by a late local settle: an op with
    /// the `local_expiry` basis that is still pending or in doubt while its
    /// hold is no longer `expired` (the real settle took over and is sent
    /// with the next `seq`). Returns how many ops were resolved.
    pub fn resolve_superseded_expiry_ops(
        &mut self,
        now: OffsetDateTime,
    ) -> Result<usize, EnterpriseOpError> {
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE enterprise_budget_ops
             SET state = 'resolved', last_error_code = 'superseded_by_settle',
                 next_attempt_at = NULL, updated_at = ?1
             WHERE op = 'settle' AND basis = ?2 AND state IN ('pending', 'in_doubt')
               AND EXISTS (SELECT 1 FROM shared_pool_reservations r
                           WHERE r.id = enterprise_budget_ops.reservation_id
                             AND r.state <> 'expired')",
            rusqlite::params![rfc3339(now)?, EXPIRY_BASIS],
        )?;
        tx.commit().map_err(LedgerError::from)?;
        Ok(n)
    }

    fn ops_where(
        &self,
        installation_id: &str,
        filter: &str,
        extra: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<EnterpriseOp>, LedgerError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {OP_COLUMNS} FROM enterprise_budget_ops
             WHERE installation_id = ?1 AND {filter} ORDER BY created_at, request_id"
        ))?;
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![&installation_id];
        params.extend_from_slice(extra);
        let raws = stmt
            .query_map(params.as_slice(), read_raw_op)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raws.into_iter().map(op_from_raw).collect()
    }

    /// `reserve` ops in one state (for the daemon's lookup-then-release pass).
    pub fn enterprise_reserve_ops_in_state(
        &self,
        installation_id: &str,
        state: EnterpriseOpState,
    ) -> Result<Vec<EnterpriseOp>, LedgerError> {
        self.ops_where(
            installation_id,
            "op = 'reserve' AND state = ?2",
            &[&state.as_str()],
        )
    }

    /// `in_doubt` reserve ops that are due: what the daemon's `get` then
    /// `release` pass must resolve, and what it rediscovers after a crash.
    pub fn enterprise_unresolved_reserves(
        &self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<Vec<EnterpriseOp>, LedgerError> {
        let mut ops =
            self.enterprise_reserve_ops_in_state(installation_id, EnterpriseOpState::InDoubt)?;
        ops.retain(|op| op.next_attempt_at.is_none_or(|at| at <= now));
        Ok(ops)
    }

    /// Every `rejected` op (a conflict the authority refused; never retried).
    /// Stays listed so status and doctor can count unsynced conflicts.
    pub fn enterprise_rejected_ops(
        &self,
        installation_id: &str,
    ) -> Result<Vec<EnterpriseOp>, LedgerError> {
        self.ops_where(installation_id, "state = 'rejected'", &[])
    }

    /// Tags post-hoc charge rows that have no `charge` op yet with one. Does
    /// nothing unless enterprise mode is in force for this installation (see
    /// [`Self::set_enterprise_mode`]). Idempotent and independent of any
    /// clock. Returns the number of rows tagged. Tag and mirror everything
    /// before rotating the `installation_id` (see [`Self::set_enterprise_mode`]).
    pub fn tag_enterprise_charges(
        &mut self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<usize, EnterpriseOpError> {
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        let tagged = tag_charges_tx(&tx, installation_id, now)?;
        tx.commit().map_err(LedgerError::from)?;
        Ok(tagged)
    }

    /// Request ids of acked `reserve` ops whose local hold is still active
    /// (neither settled, released nor expired) at `now`: the lanes a lease
    /// lapse can affect. Read-only.
    pub fn enterprise_live_acked_reserve_ids(
        &self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<Vec<String>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT ro.request_id, r.expires_at
             FROM shared_pool_reservations r
             JOIN enterprise_budget_ops ro
               ON ro.reservation_id = r.id AND ro.op = 'reserve' AND ro.state = 'acked'
              AND ro.installation_id = ?1
             WHERE r.is_charge = 0 AND r.state = 'active'
             ORDER BY ro.request_id",
        )?;
        let rows = stmt
            .query_map([installation_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ids = Vec::new();
        for (request_id, expires_at) in rows {
            if parse_time(&expires_at)? > now {
                ids.push(request_id);
            }
        }
        Ok(ids)
    }

    /// Installations whose enterprise mode is recorded as in force. Read-only:
    /// doctor uses it to see mode left on after the `enterprise` block was
    /// removed (the daemon switches it off on its next pass).
    pub fn enterprise_mode_enabled_installations(&self) -> Result<Vec<String>, LedgerError> {
        let mut stmt = self.conn.prepare(
            "SELECT installation_id FROM enterprise_charge_scan WHERE enabled = 1
             ORDER BY installation_id",
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()
            .map_err(LedgerError::from)
    }

    /// Records that enterprise mode is now in force (`true`) or not
    /// (`false`) for this installation. Enabling when already enabled is a
    /// no-op, so a daemon restart never moves the boundary. Enabling from off
    /// baselines every charge row that exists untagged at that moment: they
    /// are never tagged, so history and rows booked while it was off are
    /// never mirrored. Disabling first tags every charge booked while it was
    /// on, so none is dropped. Returns the rows tagged by that final scan.
    ///
    /// The flag is durable, so a daemon killed after the `enterprise` block
    /// was removed still reads `enabled`. The daemon must therefore call
    /// `set_enterprise_mode(.., false, ..)` (which makes that final tag) on
    /// every start where the block is absent, not only on a live transition.
    /// It must likewise drain (tag, then mirror every backlog item) before
    /// any `installation_id` rotation: ops and the enabled flag are keyed by
    /// the id, so work left under the old id would never be tagged or sent.
    pub fn set_enterprise_mode(
        &mut self,
        installation_id: &str,
        enabled: bool,
        now: OffsetDateTime,
    ) -> Result<usize, EnterpriseOpError> {
        let tx = begin(&mut self.conn, TransactionBehavior::Immediate)?;
        let now_text = rfc3339(now)?;
        let was_enabled: Option<bool> = tx
            .query_row(
                "SELECT enabled FROM enterprise_charge_scan WHERE installation_id = ?1",
                [installation_id],
                |row| row.get(0),
            )
            .optional()?;
        let mut tagged = 0;
        match (enabled, was_enabled) {
            (true, Some(true)) | (false, None | Some(false)) => {}
            (true, _) => {
                tx.execute(
                    "INSERT OR IGNORE INTO enterprise_charge_baseline (reservation_id)
                     SELECT r.id FROM shared_pool_reservations r
                     WHERE r.is_charge = 1
                       AND NOT EXISTS (SELECT 1 FROM enterprise_budget_ops m
                                       WHERE m.reservation_id = r.id AND m.op = 'charge')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO enterprise_charge_scan (installation_id, enabled, updated_at)
                     VALUES (?1, 1, ?2)
                     ON CONFLICT (installation_id)
                     DO UPDATE SET enabled = 1, updated_at = ?2",
                    rusqlite::params![installation_id, now_text],
                )?;
            }
            (false, Some(true)) => {
                tagged = tag_charges_tx(&tx, installation_id, now)?;
                tx.execute(
                    "UPDATE enterprise_charge_scan SET enabled = 0, updated_at = ?1
                     WHERE installation_id = ?2",
                    rusqlite::params![now_text, installation_id],
                )?;
            }
        }
        tx.commit().map_err(LedgerError::from)?;
        Ok(tagged)
    }
    /// Pending and in-doubt ops of `installation_id` plus backlog items that
    /// have no op yet: what [`Self::abandon_enterprise_installation`] would
    /// resolve. Read-only; due or backing off alike.
    pub fn enterprise_owed_ops(
        &self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<AbandonedOps, LedgerError> {
        let (mut count, mut amount) = self.owed_op_sums(installation_id)?;
        let horizon = now + Duration::days(3650);
        for item in self.enterprise_mirror_backlog(installation_id, horizon, usize::MAX)? {
            if item.op.is_none() {
                count += 1;
                amount = amount.saturating_add(item.amount);
            }
        }
        Ok(AbandonedOps { count, amount })
    }

    fn owed_op_sums(&self, installation_id: &str) -> Result<(u64, u64), LedgerError> {
        let (count, amount): (i64, i64) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(amount), 0) FROM enterprise_budget_ops
             WHERE installation_id = ?1 AND state IN ('pending', 'in_doubt')",
            [installation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((
            u64::try_from(count).map_err(|_| invalid())?,
            u64::try_from(amount).map_err(|_| invalid())?,
        ))
    }

    /// Gives up everything `installation_id` owes the authority, for a state
    /// directory that is a copy of the installation that owns the id (the
    /// original sends those ops; the copy must never send them under it).
    /// One immediate transaction: tags charges and turns the mode off
    /// ([`Self::set_enterprise_mode`]), journals every unjournalled backlog
    /// item as `pending`, then marks every `pending` or `in_doubt` op of the
    /// id `resolved` with [`ABANDONED_CLONE_CODE`].
    ///
    /// This is the one place an op leaves `pending` or `in_doubt` without an
    /// authority answer or a lookup, so it bypasses `may_become`; the state
    /// is an existing one, so no migration is needed. Idempotent: a second
    /// call finds nothing and returns zero.
    pub fn abandon_enterprise_installation(
        &mut self,
        installation_id: &str,
        now: OffsetDateTime,
    ) -> Result<AbandonedOps, EnterpriseOpError> {
        self.with_immediate_transaction(|store| {
            store.set_enterprise_mode(installation_id, false, now)?;
            let horizon = now + Duration::days(3650);
            for item in store.enterprise_mirror_backlog(installation_id, horizon, usize::MAX)? {
                if item.op.is_some() {
                    continue;
                }
                let key = uuid::Uuid::new_v4().to_string();
                match store.ensure_enterprise_mirror_op(
                    NewMirrorOp {
                        request_id: &key,
                        installation_id,
                        kind: item.kind,
                        reservation_id: item.reservation_id,
                        amount: item.amount,
                        basis: item.basis,
                    },
                    now,
                ) {
                    Ok(_) => {}
                    Err(EnterpriseOpError::Ledger(e)) => return Err(e.into()),
                    // An id or amount conflict journals nothing for this item.
                    Err(_) => {}
                }
            }
            let (count, amount) = store.owed_op_sums(installation_id)?;
            store.conn.execute(
                "UPDATE enterprise_budget_ops
                 SET state = 'resolved', last_error_code = ?1, next_attempt_at = NULL,
                     updated_at = ?2
                 WHERE installation_id = ?3 AND state IN ('pending', 'in_doubt')",
                rusqlite::params![ABANDONED_CLONE_CODE, rfc3339(now)?, installation_id],
            )?;
            Ok::<_, EnterpriseOpError>(AbandonedOps { count, amount })
        })
    }
}
