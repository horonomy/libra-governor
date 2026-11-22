//! Enterprise budget authority wiring for the daemon (HORO-2570, ADR-0027,
//! `docs/corporate-budget/contract.md`).
//!
//! With an `enterprise` block in `shared-budget.json` the authority, not
//! this installation, owns the pool balance. [`prepare`] resolves the
//! approved registration; [`authority_reserve`] is the synchronous `reserve`
//! after the local hold; [`renewal_decision`] enforces the reuse rules of
//! contract sections 6 and 9; [`reconcile`] mirrors settled, released and
//! charged rows and recovers in-doubt reserves with `get` then `release`
//! (never a replay). Every failure here fails closed: nothing falls back to
//! the local cap alone or to unlimited.
//!
//! # What this module never does
//!
//! It never reads a provider snapshot, never feeds a capacity source, and
//! never spawns a connector for a status read ([`snapshot`] is ledger and
//! memory only). The connector client is the only process boundary; Core
//! gains no HTTP client.
//!
//! # State
//!
//! `<state_dir>/corporate-budget/installation_id` (a random UUID, created at
//! first use, `0600`), `installation_binding` (ties the id to this directory
//! so a copy is refused, see [`crate::enterprise_binding`]) and `lane_key`
//! (random, `0600`, the HMAC key of the `lane_ref` the authority sees). Leases and the cached balance live in
//! process memory only: a restart counts every lease as elapsed.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use corporate_budget::client::{CallError, Client};
use corporate_budget::registration::load_registrations;
use corporate_budget::wire::{
    Amount, DenyCode, Envelope, ErrorCode, HoldState, Id, ReserveResult, Retry,
};
use libra_governor_domain::{ReservationState, SharedPoolReservation};
use libra_governor_ledger::{
    AbandonedOps, EnterpriseOp, EnterpriseOpError, EnterpriseOpKind, EnterpriseOpState,
    LedgerStore, MirrorBacklogItem, NewMirrorOp, OpDetail, OrphanExpiries,
};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use libra_governor_protocol::{
    EnterpriseBalanceView, EnterpriseOrphanView, EnterpriseStatus, SharedBudgetDenyReason,
    SHARED_BUDGET_GUARANTEE_ENTERPRISE,
};

use crate::shared_budget::{SharedBudgetError, SharedBudgetRuntime};
use crate::shared_budget_file::{EnterpriseSelector, SharedBudgetFileState};

/// Directory under the state directory that holds the connector
/// registrations and this installation's identity.
pub const HOME_DIR_NAME: &str = "corporate-budget";
const INSTALLATION_FILE: &str = "installation_id";
const LANE_KEY_FILE: &str = "lane_key";
/// Pricing identity sent with a settle: the pinned table plus the file's
/// overrides, as ADR-0026 prices every settlement.
/// Journal code of an in-doubt reserve whose `get` found the hold granted or
/// lapsed: the next pass resumes at `release`.
const RELEASE_PENDING: &str = "release_pending";
const PRICING_VERSION: &str = "libra-shared-budget-pricing";
/// Calls a start-up drain may make (contract section 5: up to 8).
pub const STARTUP_DRAIN_CALLS: usize = 8;
/// Longest text taken from the authority for display.
const MAX_DISPLAY_CHARS: usize = 64;

/// Why an `Admit` or `Check` is denied under the enterprise block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Denial {
    pub reason: SharedBudgetDenyReason,
    pub detail: String,
}

impl Denial {
    fn config(detail: impl Into<String>) -> Self {
        Self {
            reason: SharedBudgetDenyReason::ConfigInvalid,
            detail: detail.into(),
        }
    }

    fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            reason: SharedBudgetDenyReason::AuthorityUnavailable,
            detail: detail.into(),
        }
    }

    /// `Check` found no live hold the authority acknowledged for the lane.
    pub(crate) fn no_acked_hold() -> Self {
        Self::unavailable("no_acked_hold")
    }

    fn denied(detail: impl Into<String>) -> Self {
        Self {
            reason: SharedBudgetDenyReason::AuthorityDenied,
            detail: detail.into(),
        }
    }
}

fn op_err(error: EnterpriseOpError) -> SharedBudgetError {
    match error {
        EnterpriseOpError::Ledger(e) => SharedBudgetError::Ledger(e),
        _ => SharedBudgetError::Internal("the enterprise op journal refused a transition"),
    }
}

fn error_code_str(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Unavailable => "unavailable",
        ErrorCode::Unauthenticated => "unauthenticated",
        ErrorCode::NotAuthorized => "not_authorized",
        ErrorCode::WrongPool => "wrong_pool",
        ErrorCode::Conflict => "conflict",
        ErrorCode::Invalid => "invalid",
        ErrorCode::Incompatible => "incompatible",
        ErrorCode::Internal => "internal",
    }
}

fn deny_code_str(code: DenyCode) -> &'static str {
    match code {
        DenyCode::Insufficient => "insufficient",
        DenyCode::NotAuthorized => "not_authorized",
        DenyCode::PoolClosed => "pool_closed",
        DenyCode::AmountTooLarge => "amount_too_large",
        DenyCode::RequestFenced => "request_fenced",
    }
}

/// The stored, never-raw code of a failed call.
fn call_code(error: &CallError) -> &'static str {
    match error {
        CallError::Registration(_) => "registration_invalid",
        CallError::Identity(_) => "approval_drift",
        CallError::Untrusted(reason) => reason.denial_code(),
        CallError::Encode(_) => "request_invalid",
        CallError::CircuitOpen { .. } => "circuit_open",
        other => other
            .code()
            .map_or("connector_failure", |code| error_code_str(code)),
    }
}

/// Section 5 deny reason for a failed call. Every reason denies the prompt.
fn denial_for(error: &CallError) -> Denial {
    let code = call_code(error);
    match error {
        CallError::Registration(_)
        | CallError::Identity(_)
        | CallError::Untrusted(_)
        | CallError::Encode(_) => Denial::config(code),
        CallError::Authority {
            code: ErrorCode::NotAuthorized,
            ..
        } => Denial::denied(code),
        _ if error.code() == Some(ErrorCode::Incompatible) => Denial::config(code),
        _ => Denial::unavailable(code),
    }
}

/// The journal state a failed reserve ends in. A request that never reached
/// the connector, or that the authority refused for good, is final; every
/// other outcome may have been applied, so it waits for `get` then `release`.
fn reserve_failure_state(error: &CallError) -> EnterpriseOpState {
    match error {
        CallError::Registration(_)
        | CallError::Identity(_)
        | CallError::Untrusted(_)
        | CallError::Encode(_)
        | CallError::CircuitOpen { .. }
        | CallError::Authority {
            code: ErrorCode::NotAuthorized,
            ..
        } => EnterpriseOpState::Rejected,
        _ => EnterpriseOpState::InDoubt,
    }
}

/// Control characters and ANSI escapes stripped, cut to 64 characters
/// (contract section 4).
fn sanitize(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if !c.is_control() {
            out.push(c);
        }
    }
    out.chars().take(MAX_DISPLAY_CHARS).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104) over `sha2`, so Core needs no further crate.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// A local moment read from both clocks. `Instant` alone does not advance
/// while the machine sleeps (macOS), so a lease or a cached balance would
/// look young after a long sleep. An age is therefore the larger of the
/// monotonic and the wall reading, and a wall clock that stepped backward
/// since the stamp makes the age unknown: callers treat unknown as elapsed
/// or stale (contract section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    mono: Instant,
    wall: SystemTime,
}

impl Stamp {
    fn now() -> Self {
        Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    /// `None` when the wall clock moved backward since the stamp.
    fn age(&self) -> Option<Duration> {
        let wall = SystemTime::now().duration_since(self.wall).ok()?;
        Some(self.mono.elapsed().max(wall))
    }

    /// For display only: the age even across a backward wall step.
    fn age_for_display(&self) -> Duration {
        let wall = SystemTime::now()
            .duration_since(self.wall)
            .unwrap_or(Duration::ZERO);
        self.mono.elapsed().max(wall)
    }
}

/// The local lease of one acked reserve: when it was sent, how long the
/// authority gave it, and (test seam only) how much longer it has run.
#[derive(Debug, Clone, Copy)]
struct Lease {
    sent: Stamp,
    secs: Duration,
    aged: Duration,
}

impl Lease {
    fn live(&self) -> bool {
        self.sent
            .age()
            .is_some_and(|age| age.saturating_add(self.aged) < self.secs)
    }
}

/// The authority's last balance answer, kept for display and the renewal
/// freshness test. Never a source of admission by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedBalance {
    pub window_id: String,
    pub limit: i64,
    pub spent_settled: i64,
    pub held_active: i64,
    pub spent_other: i64,
    pub remaining: i64,
    pub version: i64,
    /// Local receipt time; freshness never uses the authority's clock.
    pub received: Stamp,
    /// Sanitized authority timestamp, display only.
    pub as_of: String,
}

pub(crate) struct Active {
    pub(crate) client: Client,
    pub(crate) installation_id: String,
    lane_key: Vec<u8>,
    /// Reserve request id to its local lease, counted on both clocks. One
    /// entry per acked reserve; [`prune_leases`] drops it once the hold is
    /// no longer active (L3), after which the lease reads as elapsed.
    leases: HashMap<String, Lease>,
    balance: Option<CachedBalance>,
    mode_on: bool,
}

impl Active {
    fn lane_ref(&self, session_id: &str, agent_id: Option<&str>) -> String {
        let agent = agent_id.map_or_else(|| "-".to_string(), |a| format!("{}:{a}", a.len()));
        let message = format!("{}:{session_id}|{agent}", session_id.len());
        hex(&hmac_sha256(&self.lane_key, message.as_bytes()))
    }

    fn new_request_id(&self) -> String {
        format!("{}:{}", self.installation_id, Uuid::new_v4())
    }

    fn lease_elapsed(&self, request_id: &str) -> bool {
        !self.leases.get(request_id).is_some_and(Lease::live)
    }

    fn balance_is_fresh(&self) -> bool {
        let max = self.client.registration().binding.max_staleness_secs;
        self.balance
            .as_ref()
            .is_some_and(|b| b.received.age().is_some_and(|age| age.as_secs() <= max))
    }

    /// Caches the envelope's balance. A lower version is ignored only
    /// within the same window (contract section 4); it never gates a grant.
    fn note_envelope(&mut self, envelope: &Envelope) {
        let Some(balance) = &envelope.balance else {
            return;
        };
        let window_id = envelope.window.id.as_str().to_string();
        let version = balance.version.value();
        if let Some(cached) = &self.balance {
            if cached.window_id == window_id && version < cached.version {
                return;
            }
        }
        self.balance = Some(CachedBalance {
            window_id,
            limit: balance.limit.value(),
            spent_settled: balance.spent_settled.value(),
            held_active: balance.held_active.value(),
            spent_other: balance.spent_other.value(),
            remaining: balance.remaining.value(),
            version,
            received: Stamp::now(),
            as_of: sanitize(envelope.as_of.as_str()),
        });
    }
}

/// The enterprise state of one daemon: the client and its breaker, shared by
/// admission and the reconciler. Empty until the first enterprise request.
#[derive(Default)]
pub struct EnterpriseRuntime {
    active: Mutex<Option<Active>>,
    /// Set once the ledger's enterprise mode was switched off for the
    /// current block-less configuration, so the local path pays the check
    /// once per transition. Cleared whenever the block is seen again.
    off_synced: AtomicBool,
}

impl EnterpriseRuntime {
    /// Test seam: counts every tracked lease as having run `by` longer, as
    /// if that much monotonic time had passed in a running daemon. Nothing
    /// in production calls it.
    #[doc(hidden)]
    pub fn age_leases(&self, by: Duration) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = guard.as_mut() {
            for lease in active.leases.values_mut() {
                lease.aged = lease.aged.saturating_add(by);
            }
        }
    }

    /// Test seam: how many leases are tracked.
    #[doc(hidden)]
    pub fn lease_count(&self) -> usize {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map_or(0, |active| active.leases.len())
    }
}

pub(crate) type Guard<'a> = MutexGuard<'a, Option<Active>>;

struct Identity {
    installation_id: String,
    lane_key: Vec<u8>,
}

fn read_trimmed(path: &Path) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(path)?.trim().to_string())
}

/// Publishes `text` at `path` atomically: written to a private (`0600`) temp
/// file first, then hard-linked into place, which fails if `path` exists. No
/// reader ever sees a partial file, and the content is never readable by
/// anyone else, even for an instant.
fn publish_new(path: &Path, text: &str) -> std::io::Result<()> {
    let temp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let linked = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(&temp);
    linked
}

/// Reads one identity file, creating it (when allowed) from `fresh`. Losing
/// a creation race re-reads the winner's value.
fn identity_file(
    home: &Path,
    name: &str,
    create: bool,
    fresh: impl Fn() -> String,
) -> Result<String, Denial> {
    let path = home.join(name);
    match read_trimmed(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
            std::fs::create_dir_all(home).map_err(|_| Denial::config("identity_unwritable"))?;
            match publish_new(&path, &fresh()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(Denial::config("identity_unwritable")),
            }
            read_trimmed(&path).map_err(|_| Denial::config("identity_unreadable"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(Denial::config("installation_unregistered"))
        }
        Err(_) => Err(Denial::config("identity_unreadable")),
    }
}

fn load_identity(home: &Path, create: bool) -> Result<Identity, Denial> {
    let installation_id = identity_file(home, INSTALLATION_FILE, create, || {
        Uuid::new_v4().to_string()
    })?;
    if Uuid::parse_str(&installation_id).is_err() {
        return Err(Denial::config("installation_id_invalid"));
    }
    // A copied state directory carries this id: refuse it (and a garbled
    // binding) before anything is sent under the id. Binds a legacy id only
    // where the caller may create state.
    crate::enterprise_binding::require_bound(home, create).map_err(Denial::config)?;
    let lane_key = identity_file(home, LANE_KEY_FILE, create, || {
        format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
    })?;
    if lane_key.len() < 32 {
        return Err(Denial::config("lane_key_invalid"));
    }
    // The key is the HMAC secret behind `lane_ref`: refuse one another user
    // could have read.
    let mode = std::fs::metadata(home.join(LANE_KEY_FILE))
        .map_err(|_| Denial::config("identity_unreadable"))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(Denial::config("lane_key_permissions"));
    }
    Ok(Identity {
        installation_id,
        lane_key: lane_key.into_bytes(),
    })
}

fn state_dir(rt: &SharedBudgetRuntime) -> Option<PathBuf> {
    rt.loaded()
        .path
        .as_ref()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
}

/// Resolves the selected registration and returns the locked state. The
/// registration file is re-read on every call so a disabled, unapproved or
/// edited registration takes effect from the next decision; the client (and
/// its breaker) is kept while the registration is unchanged. The connector's
/// approved identity is re-measured by the client before every spawn.
pub(crate) fn prepare<'a>(
    runtime: &'a EnterpriseRuntime,
    state_dir: Option<&Path>,
    selector: &EnterpriseSelector,
    create_identity: bool,
) -> Result<Guard<'a>, Denial> {
    prepare_with(runtime, state_dir, selector, create_identity, true)
}

/// Cause code of a non-blocking [`prepare_with`] that found the runtime in use.
const RUNTIME_BUSY: &str = "runtime_busy";

/// [`prepare`], optionally refusing to wait for the runtime lock. An
/// admission holds it across a connector call (up to the registration's
/// timeout), so a status read must not queue behind it.
fn prepare_with<'a>(
    runtime: &'a EnterpriseRuntime,
    state_dir: Option<&Path>,
    selector: &EnterpriseSelector,
    create_identity: bool,
    blocking: bool,
) -> Result<Guard<'a>, Denial> {
    // Probe first so a busy runtime is reported as busy, not as whatever the
    // registration files happen to say.
    if !blocking
        && matches!(
            runtime.active.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    {
        return Err(Denial::unavailable(RUNTIME_BUSY));
    }
    // The block is in force: a later removal must switch the mode off again.
    runtime.off_synced.store(false, Ordering::SeqCst);
    let dir = state_dir.ok_or_else(|| Denial::config("no_state_directory"))?;
    let home = dir.join(HOME_DIR_NAME);
    let registration = load_registrations(&home.join("registrations"))
        .map_err(|_| Denial::config("registration_unreadable"))?
        .into_iter()
        .find(|r| r.registration_id.as_str() == selector.registration_id)
        .ok_or_else(|| Denial::config("registration_missing"))?;
    if !registration.enabled {
        return Err(Denial::config("registration_disabled"));
    }
    if !registration.approval.approved {
        return Err(Denial::config("registration_unapproved"));
    }
    let identity = load_identity(&home, create_identity)?;
    let mut guard = if blocking {
        runtime.active.lock().unwrap_or_else(|e| e.into_inner())
    } else {
        match runtime.active.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(Denial::unavailable(RUNTIME_BUSY))
            }
        }
    };
    let unchanged = guard.as_ref().is_some_and(|a| {
        a.client.registration() == &registration && a.installation_id == identity.installation_id
    });
    if !unchanged {
        *guard = Some(Active {
            client: Client::new(registration, identity.installation_id.clone()),
            installation_id: identity.installation_id,
            lane_key: identity.lane_key,
            leases: HashMap::new(),
            balance: None,
            mode_on: false,
        });
    }
    Ok(guard)
}

/// The selector in force, only for a valid file that carries the block.
fn selector_of(state: &SharedBudgetFileState) -> Option<EnterpriseSelector> {
    match state {
        SharedBudgetFileState::Valid(cfg) => cfg.enterprise.clone(),
        _ => None,
    }
}

/// Records that enterprise mode is in force. Enabling when already enabled
/// is a no-op in the ledger, so a restart never moves its boundary.
pub(crate) fn ensure_mode(
    active: &mut Active,
    ledger: &mut LedgerStore,
    now: OffsetDateTime,
) -> Result<(), SharedBudgetError> {
    if !active.mode_on {
        ledger
            .set_enterprise_mode(&active.installation_id, true, now)
            .map_err(op_err)?;
        active.mode_on = true;
    }
    Ok(())
}

/// Switches the ledger's enterprise mode off when the block is no longer in
/// force, on the first request after a live removal (and at start-up). That
/// makes the ledger's final charge tag, so no charge booked while the block
/// was in force is dropped. The in-memory client belongs to the block that
/// is gone: a block added later starts from a fresh one and records the mode
/// again. A state directory that never registered an installation has
/// nothing to switch off.
pub(crate) fn ensure_mode_off(
    rt: &SharedBudgetRuntime,
    ledger: &mut LedgerStore,
    now: OffsetDateTime,
) -> Result<(), SharedBudgetError> {
    let runtime = rt.enterprise();
    if runtime.off_synced.load(Ordering::SeqCst) {
        return Ok(());
    }
    if let Some(home) = state_dir(rt).map(|d| d.join(HOME_DIR_NAME)) {
        if let Ok(id) = read_trimmed(&home.join(INSTALLATION_FILE)) {
            ledger
                .set_enterprise_mode(&id, false, now)
                .map_err(op_err)?;
        }
    }
    *runtime.active.lock().unwrap_or_else(|e| e.into_inner()) = None;
    runtime.off_synced.store(true, Ordering::SeqCst);
    Ok(())
}

/// Takes a lane's live hold out of service so a fresh reserve can follow.
///
/// A hold whose reserve the authority never confirmed (`pending` or
/// `in_doubt`) cannot have backed a turn, so it is released and its prompts
/// forgotten. Every other live hold (lease elapsed, a restart, a hold
/// booked before the block) has carried turns: it is expired with its prompt
/// rows kept, so it stays keyed to its own request id and its spend is
/// carried by the lane's next settle (superseded expiry) or stays counted by
/// the authority (orphan expiry), never refunded (contract sections 3 and 6).
pub(crate) fn retire_hold(
    ledger: &mut LedgerStore,
    hold: &SharedPoolReservation,
    now: OffsetDateTime,
) -> Result<(), SharedBudgetError> {
    let never_confirmed = ledger
        .enterprise_reserve_op_for(hold.id)?
        .is_some_and(|op| {
            matches!(
                op.state,
                EnterpriseOpState::Pending | EnterpriseOpState::InDoubt
            )
        });
    if never_confirmed {
        ledger.release_and_forget_unstarted_shared(hold.id, now)?;
    } else {
        ledger.expire_shared_hold(hold.id, now)?;
    }
    Ok(())
}

/// A new hold may not be reserved while the circuit is open: Admit denies
/// before anything is journalled (contract section 5).
pub(crate) fn precheck_circuit(active: &Active) -> Result<(), Denial> {
    if active.client.breaker().would_allow(Instant::now()) {
        Ok(())
    } else {
        Err(Denial::unavailable("circuit_open"))
    }
}

/// A fresh request id for a new hold.
pub(crate) fn new_request_id(active: &Active) -> String {
    active.new_request_id()
}

fn release_local(
    ledger: &mut LedgerStore,
    hold: &SharedPoolReservation,
    now: OffsetDateTime,
) -> Result<(), SharedBudgetError> {
    // Released now, already final, or gone: in each case no local hold
    // remains active for the denied prompt.
    ledger.release_and_forget_unstarted_shared(hold.id, now)?;
    Ok(())
}

/// The synchronous authority `reserve` for a hold the ledger just granted
/// together with its `pending` op (admission sequence steps 4 and 5).
/// `Ok(Ok(()))` means the authority granted and the op is `acked`; any other
/// outcome releases the local hold and returns the denial. An outcome that
/// may have been applied leaves the op `in_doubt` for `get` then `release`;
/// the reserve is never replayed.
pub(crate) fn authority_reserve(
    active: &mut Active,
    ledger: &mut LedgerStore,
    hold: &SharedPoolReservation,
    op: &EnterpriseOp,
    now: OffsetDateTime,
) -> Result<Result<(), Denial>, SharedBudgetError> {
    let amount = Amount::parse(&hold.amount.to_string())
        .map_err(|_| SharedBudgetError::Internal("a hold amount is not a wire amount"))?;
    let lane_ref = active.lane_ref(&hold.session_id, hold.agent_id.as_deref());
    let lease = Duration::from_secs(active.client.registration().binding.lease_secs);
    let sent = Stamp::now();
    match active.client.reserve(&op.request_id, amount, &lane_ref) {
        Ok(frame) => {
            active.note_envelope(&frame.envelope);
            let version = frame.envelope.balance.as_ref().map(|b| b.version.value());
            match &frame.result {
                ReserveResult::Granted { .. } => {
                    ledger
                        .transition_enterprise_op(
                            &op.request_id,
                            EnterpriseOpState::Acked,
                            now,
                            OpDetail {
                                error_code: None,
                                authority_version: version,
                            },
                        )
                        .map_err(op_err)?;
                    // Conservative: counted from before the send, and a
                    // lease too large for `Instant` simply counts as elapsed.
                    if sent.mono.checked_add(lease).is_some() {
                        active.leases.insert(
                            op.request_id.clone(),
                            Lease {
                                sent,
                                secs: lease,
                                aged: Duration::ZERO,
                            },
                        );
                    }
                    Ok(Ok(()))
                }
                ReserveResult::Denied { code } => {
                    ledger
                        .transition_enterprise_op(
                            &op.request_id,
                            EnterpriseOpState::Rejected,
                            now,
                            OpDetail {
                                error_code: Some(deny_code_str(*code)),
                                authority_version: version,
                            },
                        )
                        .map_err(op_err)?;
                    release_local(ledger, hold, now)?;
                    Ok(Err(Denial::denied(deny_code_str(*code))))
                }
            }
        }
        Err(error) => {
            ledger
                .transition_enterprise_op(
                    &op.request_id,
                    reserve_failure_state(&error),
                    now,
                    OpDetail {
                        error_code: Some(call_code(&error)),
                        authority_version: None,
                    },
                )
                .map_err(op_err)?;
            release_local(ledger, hold, now)?;
            Ok(Err(denial_for(&error)))
        }
    }
}

/// What to do with a lane's live local hold at a new `Admit`.
pub(crate) enum Renewal {
    /// Reuse it (the existing renewal path).
    Reuse,
    /// Never reuse: release it locally and take the fresh-reserve path with
    /// a new request id.
    ReleaseAndReserve,
    Deny(Denial),
}

/// Contract sections 6 and 9. A hold is reused only while its reserve op is
/// `acked` under this installation; a new turn also needs an unelapsed local
/// lease and a fresh cached balance covering the turn hold, else one
/// `balance` call.
pub(crate) fn renewal_decision(
    active: &mut Active,
    ledger: &LedgerStore,
    hold: &SharedPoolReservation,
    new_turn: bool,
    turn_hold: u64,
) -> Result<Renewal, SharedBudgetError> {
    let Some(op) = ledger.enterprise_reserve_op_for(hold.id)? else {
        return Ok(Renewal::ReleaseAndReserve);
    };
    if op.state != EnterpriseOpState::Acked || op.installation_id != active.installation_id {
        return Ok(Renewal::ReleaseAndReserve);
    }
    if !new_turn {
        return Ok(Renewal::Reuse);
    }
    if active.lease_elapsed(&op.request_id) {
        return Ok(Renewal::ReleaseAndReserve);
    }
    let needed = i64::try_from(turn_hold).unwrap_or(i64::MAX);
    let held = i64::try_from(hold.amount).unwrap_or(i64::MAX);
    let covers = |a: &Active| {
        a.balance_is_fresh()
            && a.balance
                .as_ref()
                .is_some_and(|b| b.remaining.saturating_add(held) >= needed)
    };
    if covers(active) {
        return Ok(Renewal::Reuse);
    }
    match active.client.balance() {
        Ok(frame) => {
            active.note_envelope(&frame.envelope);
            if covers(active) {
                Ok(Renewal::Reuse)
            } else {
                Ok(Renewal::Deny(Denial::denied("insufficient")))
            }
        }
        Err(error) => Ok(Renewal::Deny(denial_for(&error))),
    }
}

/// `Check` under the block: only a lane with a live hold whose reserve the
/// authority acknowledged is `admitted`; there is no local-only admit.
pub(crate) fn lane_hold_is_acked(
    active: &Active,
    ledger: &LedgerStore,
    hold: Option<&SharedPoolReservation>,
) -> Result<bool, SharedBudgetError> {
    let Some(hold) = hold else {
        return Ok(false);
    };
    Ok(ledger
        .enterprise_reserve_op_for(hold.id)?
        .is_some_and(|op| {
            op.state == EnterpriseOpState::Acked && op.installation_id == active.installation_id
        }))
}

/// Denies when the connector or its registration no longer matches the
/// approval (contract section 8) or its path is no longer trusted: measured
/// from disk, the connector is not run. Check and Admit call this so a swapped connector is refused even on a
/// path that would spawn nothing (reusing an acked hold, a fresh cache).
fn deny_on_drift(guard: &Guard<'_>) -> Result<(), Denial> {
    let registration = active_ref(guard).client.registration();
    corporate_budget::identity::verify_identity(registration)
        .map_err(|_| Denial::config("approval_drift"))?;
    // The same path-permission check the client runs before a spawn, so a
    // connector directory made writable after approval is denied on paths
    // that would spawn nothing too.
    corporate_budget::trust::check_registration(registration)
        .map_err(|refusal| Denial::config(refusal.reason.denial_code()))
}

/// Locks the enterprise state for `Check` (read-only: the identity is never
/// created here).
pub(crate) fn prepare_for_check<'a>(
    rt: &'a SharedBudgetRuntime,
    selector: &EnterpriseSelector,
) -> Result<Guard<'a>, Denial> {
    let guard = prepare(rt.enterprise(), state_dir(rt).as_deref(), selector, false)?;
    deny_on_drift(&guard)?;
    Ok(guard)
}

/// Locks the enterprise state for `Admit` and records enterprise mode.
pub(crate) fn prepare_for_admit<'a>(
    rt: &'a SharedBudgetRuntime,
    ledger: &mut LedgerStore,
    selector: &EnterpriseSelector,
) -> Result<Result<Guard<'a>, Denial>, SharedBudgetError> {
    let mut guard = match prepare(rt.enterprise(), state_dir(rt).as_deref(), selector, true) {
        Ok(guard) => guard,
        Err(denial) => return Ok(Err(denial)),
    };
    if let Err(denial) = deny_on_drift(&guard) {
        return Ok(Err(denial));
    }
    let active = guard.as_mut().expect("prepare leaves the state populated");
    ensure_mode(active, ledger, rt.now())?;
    Ok(Ok(guard))
}

/// The authority's last reported remaining, for a denial's display.
pub(crate) fn cached_remaining(active: &Active) -> Option<i64> {
    active.balance.as_ref().map(|b| b.remaining)
}

pub(crate) fn active_mut<'g>(guard: &'g mut Guard<'_>) -> &'g mut Active {
    guard.as_mut().expect("prepare leaves the state populated")
}

pub(crate) fn active_ref<'g>(guard: &'g Guard<'_>) -> &'g Active {
    guard.as_ref().expect("prepare leaves the state populated")
}

/// What one reconciler pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Connector calls made.
    pub calls: usize,
    /// Mirror ops the authority acknowledged.
    pub acked: usize,
    /// In-doubt reserves resolved by `get` (and `release` when granted).
    pub resolved: usize,
    /// Mirror ops finally refused (conflict, `never`, or a final mismatch).
    pub rejected: usize,
    /// Calls that failed and were left to back off.
    pub failed: usize,
    /// Mirror ops the journal refused to record (amount or id conflict);
    /// nothing was sent for them.
    pub refused: usize,
    /// Why the pass stopped early: `circuit_open` or a registration cause.
    pub paused: Option<String>,
}

fn breaker_allows(active: &Active, report: &mut ReconcileReport) -> bool {
    if active.client.breaker().would_allow(Instant::now()) {
        true
    } else {
        report.paused = Some("circuit_open".to_string());
        false
    }
}

/// A call failure on an op that stays retryable: back off, unless the call
/// never started (config or identity), which pauses the pass instead.
fn note_failure(
    ledger: &mut LedgerStore,
    request_id: &str,
    error: &CallError,
    now: OffsetDateTime,
    report: &mut ReconcileReport,
) -> Result<(), SharedBudgetError> {
    note_failure_as(ledger, request_id, error, None, now, report)
}

/// [`note_failure`] storing `code` instead of the call's own code, for a
/// state the next pass must resume from.
fn note_failure_as(
    ledger: &mut LedgerStore,
    request_id: &str,
    error: &CallError,
    code: Option<&str>,
    now: OffsetDateTime,
    report: &mut ReconcileReport,
) -> Result<(), SharedBudgetError> {
    if matches!(
        error,
        CallError::Registration(_)
            | CallError::Identity(_)
            | CallError::Untrusted(_)
            | CallError::CircuitOpen { .. }
    ) {
        report.paused = Some(call_code(error).to_string());
        return Ok(());
    }
    ledger
        .record_enterprise_op_failure(request_id, code.unwrap_or_else(|| call_code(error)), now)
        .map_err(op_err)?;
    report.failed += 1;
    Ok(())
}

fn resolve(
    ledger: &mut LedgerStore,
    request_id: &str,
    now: OffsetDateTime,
    report: &mut ReconcileReport,
) -> Result<(), SharedBudgetError> {
    ledger
        .transition_enterprise_op(
            request_id,
            EnterpriseOpState::Resolved,
            now,
            OpDetail::default(),
        )
        .map_err(op_err)?;
    report.resolved += 1;
    Ok(())
}

/// In-doubt recovery (contract section 9): `get`; a granted or lapsed hold
/// is `release`d (it never started), anything else is resolved. The authority
/// fences the id on `unknown`, so a late reserve cannot become an orphan.
fn recover_reserve(
    active: &mut Active,
    ledger: &mut LedgerStore,
    op: &EnterpriseOp,
    now: OffsetDateTime,
    budget: Budget,
    report: &mut ReconcileReport,
) -> Result<(), SharedBudgetError> {
    // An earlier pass already saw the hold granted or lapsed and ran out of
    // budget (or the release failed): resume at `release`, no second `get`.
    if op.last_error_code.as_deref() != Some(RELEASE_PENDING) {
        report.calls += 1;
        let state = match active.client.get(&op.request_id) {
            Ok(frame) => frame.result.state,
            Err(error) => return note_failure(ledger, &op.request_id, &error, now, report),
        };
        if !matches!(state, HoldState::Granted | HoldState::Lapsed) {
            return resolve(ledger, &op.request_id, now, report);
        }
        if budget.spent(report.calls) || !breaker_allows(active, report) {
            ledger
                .record_enterprise_op_failure(&op.request_id, RELEASE_PENDING, now)
                .map_err(op_err)?;
            return Ok(());
        }
    }
    report.calls += 1;
    match active.client.release(&op.request_id) {
        Ok(_) => resolve(ledger, &op.request_id, now, report),
        Err(error) => note_failure_as(
            ledger,
            &op.request_id,
            &error,
            Some(RELEASE_PENDING),
            now,
            report,
        ),
    }
}

/// The journalled op for a backlog item: the one already there (a retry), or
/// a new `pending` one. A journal entry the ledger refuses (amount or id
/// conflict, duplicate) is counted in the report and nothing is sent for it.
fn journal_mirror_op(
    ledger: &mut LedgerStore,
    installation_id: &str,
    item: &MirrorBacklogItem,
    now: OffsetDateTime,
    report: &mut ReconcileReport,
) -> Result<Option<EnterpriseOp>, SharedBudgetError> {
    if let Some(op) = item.op.clone() {
        return Ok(Some(op));
    }
    let journal_key = Uuid::new_v4().to_string();
    match ledger.ensure_enterprise_mirror_op(
        NewMirrorOp {
            request_id: &journal_key,
            installation_id,
            kind: item.kind,
            reservation_id: item.reservation_id,
            amount: item.amount,
            basis: item.basis,
        },
        now,
    ) {
        Ok(op) => Ok(Some(op)),
        Err(EnterpriseOpError::Ledger(e)) => Err(e.into()),
        Err(_) => {
            report.refused += 1;
            Ok(None)
        }
    }
}

/// Sends one mirror op. The authority-facing id of a settle or release is
/// the reserve's; a charge uses its own journalled random id.
///
/// The `settle` amend path (a higher `seq` once an earlier settle of the hold
/// is acked) is reachable: the mirror of a superseded expired hold is `seq 1`
/// (`local_expiry`, actual 0), and a late real settle of the same hold is
/// journalled and sent as the next `seq`, which the authority applies as an
/// amend (`a_late_settle_after_a_mirrored_local_expiry_is_sent_as_seq_2_and_amends`
/// in `tests/enterprise_admission.rs`).
fn mirror_one(
    active: &mut Active,
    ledger: &mut LedgerStore,
    item: MirrorBacklogItem,
    now: OffsetDateTime,
    report: &mut ReconcileReport,
) -> Result<(), SharedBudgetError> {
    let Some(op) = journal_mirror_op(ledger, &active.installation_id, &item, now, report)? else {
        return Ok(());
    };
    if op.state.is_final() {
        return Ok(());
    }
    let reserve_id = item.reserve_request_id.clone().unwrap_or_default();
    let expected = i64::try_from(item.amount).unwrap_or(i64::MAX);
    let usage_known = item.usage_known.unwrap_or(false);
    let pricing =
        Id::new(PRICING_VERSION).map_err(|_| SharedBudgetError::Internal("pricing id invalid"))?;
    let amount = Amount::parse(&item.amount.to_string())
        .map_err(|_| SharedBudgetError::Internal("a mirrored amount is not a wire amount"))?;
    report.calls += 1;
    // (authority balance version, whether the authority's final differs from
    // ours). Only the settle result carries a final to compare.
    let sent: Result<(Option<i64>, bool), CallError> = match item.kind {
        EnterpriseOpKind::Settle => {
            let seq = op.seq.or(item.seq).unwrap_or(1);
            let frame = if item.basis.is_some() {
                active.client.settle_local_expiry(&reserve_id, seq, pricing)
            } else {
                active
                    .client
                    .settle(&reserve_id, seq, amount, usage_known, pricing)
            };
            frame.map(|f| {
                (
                    f.envelope.balance.as_ref().map(|b| b.version.value()),
                    f.result.final_amount.value() != expected,
                )
            })
        }
        EnterpriseOpKind::Release => active.client.release(&reserve_id).map(|f| {
            (
                f.envelope.balance.as_ref().map(|b| b.version.value()),
                false,
            )
        }),
        EnterpriseOpKind::Charge => {
            let hint = active
                .balance
                .as_ref()
                .and_then(|b| Id::new(b.window_id.clone()).ok());
            active
                .client
                .charge(&op.request_id, amount, usage_known, hint)
                .map(|f| {
                    (
                        f.envelope.balance.as_ref().map(|b| b.version.value()),
                        false,
                    )
                })
        }
        EnterpriseOpKind::Reserve => return Ok(()),
    };
    match sent {
        Ok((version, mismatch)) => {
            // A settle answered with a different `final` (including a
            // settle-after-release `already_final`) is the same operator
            // alarm as a conflict: rejected, never silently dropped.
            let (to, code) = if mismatch {
                (EnterpriseOpState::Rejected, Some("final_mismatch"))
            } else {
                (EnterpriseOpState::Acked, None)
            };
            ledger
                .transition_enterprise_op(
                    &op.request_id,
                    to,
                    now,
                    OpDetail {
                        error_code: code,
                        authority_version: version,
                    },
                )
                .map_err(op_err)?;
            if mismatch {
                report.rejected += 1;
            } else {
                report.acked += 1;
            }
            Ok(())
        }
        Err(
            error @ CallError::Authority {
                code: ErrorCode::Conflict,
                ..
            },
        )
        | Err(
            error @ CallError::Authority {
                retry: Retry::Never,
                ..
            },
        ) => {
            ledger
                .transition_enterprise_op(
                    &op.request_id,
                    EnterpriseOpState::Rejected,
                    now,
                    OpDetail {
                        error_code: Some(call_code(&error)),
                        authority_version: None,
                    },
                )
                .map_err(op_err)?;
            report.rejected += 1;
            Ok(())
        }
        Err(error) => note_failure(ledger, &op.request_id, &error, now, report),
    }
}

/// What one pass may spend: a number of connector calls and, optionally, wall
/// time. The accept loop is serial, so a pass bounds how long queued requests
/// can wait; a call already running always finishes.
#[derive(Clone, Copy)]
struct Budget {
    max_calls: usize,
    deadline: Option<Instant>,
}

impl Budget {
    fn new(max_calls: usize, wall: Option<Duration>) -> Self {
        Self {
            max_calls,
            deadline: wall.and_then(|w| Instant::now().checked_add(w)),
        }
    }

    /// Whether no further call may start. A pass may always make its first
    /// call, so a tiny wall budget cannot starve the backlog.
    fn spent(&self, calls: usize) -> bool {
        calls >= self.max_calls || (calls > 0 && self.deadline.is_some_and(|d| Instant::now() >= d))
    }
}

/// One reconciler pass on an already locked state: resolves stranded expiry
/// ops, tags charges, recovers in-doubt reserves, then mirrors the backlog,
/// making calls within `budget` and none while the circuit is
/// open.
fn reconcile_active(
    active: &mut Active,
    ledger: &mut LedgerStore,
    now: OffsetDateTime,
    budget: Budget,
) -> Result<ReconcileReport, SharedBudgetError> {
    let mut report = ReconcileReport::default();
    ledger.resolve_superseded_expiry_ops(now).map_err(op_err)?;
    ledger
        .tag_enterprise_charges(&active.installation_id, now)
        .map_err(op_err)?;
    let installation_id = active.installation_id.clone();
    for op in ledger.enterprise_unresolved_reserves(&installation_id, now)? {
        if budget.spent(report.calls)
            || report.paused.is_some()
            || !breaker_allows(active, &mut report)
        {
            return Ok(report);
        }
        recover_reserve(active, ledger, &op, now, budget, &mut report)?;
    }
    if budget.spent(report.calls) {
        return Ok(report);
    }
    for item in
        ledger.enterprise_mirror_backlog(&installation_id, now, budget.max_calls - report.calls)?
    {
        if budget.spent(report.calls)
            || report.paused.is_some()
            || !breaker_allows(active, &mut report)
        {
            break;
        }
        mirror_one(active, ledger, item, now, &mut report)?;
    }
    Ok(report)
}

/// A bounded reconciler pass (the tick and `Reconcile` use [`reconcile_pass`];
/// the request handlers call it with one call, start-up with
/// [`STARTUP_DRAIN_CALLS`]). Does nothing without a valid `enterprise`
/// block, and pauses (no spawn) while the registration is unusable.
pub fn reconcile(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    max_calls: usize,
) -> Result<ReconcileReport, SharedBudgetError> {
    reconcile_within(ledger, rt, max_calls, None)
}

/// [`reconcile`] that also stops starting calls once `wall` has elapsed.
pub fn reconcile_within(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    max_calls: usize,
    wall: Option<Duration>,
) -> Result<ReconcileReport, SharedBudgetError> {
    let state = rt.effective().state;
    let Some(selector) = selector_of(&state) else {
        if !matches!(state, SharedBudgetFileState::Invalid(_)) {
            ensure_mode_off(rt, ledger, rt.now())?;
        }
        return Ok(ReconcileReport::default());
    };
    let mut guard = match prepare(rt.enterprise(), state_dir(rt).as_deref(), &selector, true) {
        Ok(guard) => guard,
        Err(denial) => {
            return Ok(ReconcileReport {
                paused: Some(denial.detail),
                ..ReconcileReport::default()
            })
        }
    };
    let now = rt.now();
    let active = active_mut(&mut guard);
    ensure_mode(active, ledger, now)?;
    let report = reconcile_active(active, ledger, now, Budget::new(max_calls, wall))?;
    prune_leases(active, ledger);
    Ok(report)
}

/// Drops the lease of every hold that is no longer active. A lookup error
/// keeps the entry: a lease is forgotten only once its hold is provably
/// final, and a forgotten lease reads as elapsed (the conservative side).
fn prune_leases(active: &mut Active, ledger: &LedgerStore) {
    active
        .leases
        .retain(|request_id, _| match ledger.enterprise_op(request_id) {
            Ok(Some(op)) => match op
                .reservation_id
                .map(|id| ledger.get_shared_reservation(id))
            {
                Some(Ok(Some(hold))) => hold.state == ReservationState::Active,
                Some(Err(_)) => true,
                _ => false,
            },
            Ok(None) => false,
            Err(_) => true,
        });
}

/// Calls a scheduled or explicit pass may make (contract section 5).
pub const PASS_CALLS: usize = 8;

/// What a scheduled or explicit pass did, and what it left owed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassReport {
    pub report: ReconcileReport,
    pub in_doubt: usize,
    pub rejected_total: usize,
    pub backlog: usize,
    pub breaker_open: bool,
}

/// The wire form of a pass, for the `Reconcile` answer.
pub fn wire_report(pass: &PassReport) -> libra_governor_protocol::EnterpriseReconcileReport {
    let n = |v: usize| u64::try_from(v).unwrap_or(u64::MAX);
    libra_governor_protocol::EnterpriseReconcileReport {
        calls: n(pass.report.calls),
        acked: n(pass.report.acked),
        resolved: n(pass.report.resolved),
        rejected: n(pass.report.rejected),
        failed: n(pass.report.failed),
        refused: n(pass.report.refused),
        paused: pass.report.paused.clone(),
        in_doubt: n(pass.in_doubt),
        rejected_total: n(pass.rejected_total),
        backlog: n(pass.backlog),
        breaker_open: pass.breaker_open,
    }
}

/// Whether a valid `enterprise` block is in force right now.
pub fn block_in_force(rt: &SharedBudgetRuntime) -> bool {
    selector_of(&rt.effective().state).is_some()
}

/// The heartbeat and `Reconcile` pass: a TTL sweep first, so a hold that
/// lapsed with no traffic is expired locally (and then carried or left to
/// the authority's provisional charge by the reconciler, never released),
/// then up to `max_calls` connector calls. `None` without an `enterprise`
/// block, in which case nothing is swept.
pub fn reconcile_pass(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    max_calls: usize,
) -> Result<Option<PassReport>, SharedBudgetError> {
    reconcile_pass_within(ledger, rt, max_calls, None)
}

/// [`reconcile_pass`] with a wall-clock budget as well (see [`Budget`]).
pub fn reconcile_pass_within(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    max_calls: usize,
    wall: Option<Duration>,
) -> Result<Option<PassReport>, SharedBudgetError> {
    let in_force = block_in_force(rt);
    if in_force {
        ledger.expire_stale_shared_pool_reservations(rt.now())?;
    }
    let report = reconcile_within(ledger, rt, max_calls, wall)?;
    if !in_force {
        return Ok(None);
    }
    let mut pass = PassReport {
        report,
        ..PassReport::default()
    };
    if let Some(snapshot) = snapshot(ledger, rt)? {
        pass.in_doubt = snapshot.unresolved_reserves;
        pass.rejected_total = snapshot.rejected_ops;
        pass.backlog = snapshot.mirror_backlog;
        pass.breaker_open = snapshot.breaker_open;
    }
    Ok(Some(pass))
}

/// Daemon start, before the socket accepts: every `pending` op becomes
/// `in_doubt` and its local hold is released; with the block present the
/// mode is recorded and one bounded drain runs; with the block absent the
/// ledger's mode is switched off (which makes the final charge tag), on every
/// start and not only on a live transition.
pub fn startup(ledger: &mut LedgerStore, rt: &SharedBudgetRuntime) -> Vec<String> {
    let mut notes = Vec::new();
    let now = rt.now();
    if let Err(e) = ledger.recover_pending_enterprise_ops(now) {
        notes.push(format!("enterprise start-up recovery failed: {e}"));
    }
    let state = rt.effective().state;
    match &state {
        SharedBudgetFileState::Invalid(_) => {}
        _ if selector_of(&state).is_some() => match reconcile(ledger, rt, STARTUP_DRAIN_CALLS) {
            Ok(report) => {
                if let Some(why) = report.paused {
                    notes.push(format!("enterprise reconciler paused at start: {why}"));
                }
            }
            Err(e) => notes.push(format!("enterprise start-up drain failed: {e}")),
        },
        _ => {
            if let Err(e) = ensure_mode_off(rt, ledger, now) {
                notes.push(format!("enterprise mode could not be switched off: {e}"));
            }
        }
    }
    notes
}

#[derive(Debug, thiserror::Error)]
pub enum RotateError {
    #[error("no enterprise block is in force")]
    NotEnterprise,
    #[error("enterprise registration unusable: {0}")]
    Registration(String),
    #[error("the journal could not be drained before rotation: {0}")]
    Undrained(&'static str),
    #[error("ledger error: {0}")]
    Ledger(#[from] SharedBudgetError),
    #[error("the new installation id could not be written: {0}")]
    Io(String),
    /// This state directory is a copy of the installation that owns the id
    /// and no confirmation was given.
    #[error(
        "this state directory is a copy of the installation that owns the id; {} owed op(s) \
         ({} cents) would be abandoned, never sent",
        .owed.count, .owed.amount
    )]
    Cloned { owed: AbandonedOps },
    /// Abandoning copied ops was asked for on a directory that is not a copy.
    #[error("this state directory is not a copy; there is nothing to abandon")]
    NotCloned,
}

/// What a rotation did: the new id, and (clone rotation only) what was
/// abandoned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotateOutcome {
    pub fresh: String,
    pub abandoned: Option<AbandonedOps>,
}

/// Passes a rotation drain may make before giving up.
const MAX_DRAIN_PASSES: usize = 64;

/// Rotates the `installation_id` (the operator's re-registration step).
/// Ops and the enabled flag are keyed by the id, so everything owed to the
/// authority under the old id is tagged, recovered and mirrored first; if any
/// of it cannot be drained the id is left unchanged.
pub fn rotate_installation_id(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
) -> Result<String, RotateError> {
    rotate_installation_id_with(ledger, rt, false).map(|outcome| outcome.fresh)
}

/// [`rotate_installation_id`], classifying the state directory first. A
/// bound or unbound directory takes the drain-first path unchanged. A copy
/// (see [`crate::enterprise_binding`]) refuses with [`RotateError::Cloned`]
/// unless `abandon_copied_ops` is set, in which case the ops it carries under
/// the original's id are given up rather than drained (the original owns
/// them). `abandon_copied_ops` on anything but a copy is
/// [`RotateError::NotCloned`].
pub fn rotate_installation_id_with(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    abandon_copied_ops: bool,
) -> Result<RotateOutcome, RotateError> {
    use crate::enterprise_binding::{binding_status, BindingStatus};
    let selector = selector_of(&rt.effective().state).ok_or(RotateError::NotEnterprise)?;
    let home = state_dir(rt)
        .map(|d| d.join(HOME_DIR_NAME))
        .ok_or_else(|| RotateError::Io("no state directory".to_string()))?;
    match (binding_status(&home), abandon_copied_ops) {
        (BindingStatus::Cloned, true) => abandon_copied(ledger, rt, &home),
        (BindingStatus::Cloned, false) => {
            let id = read_trimmed(&home.join(INSTALLATION_FILE))
                .map_err(|e| RotateError::Io(e.to_string()))?;
            let owed = ledger
                .enterprise_owed_ops(&id, rt.now())
                .map_err(SharedBudgetError::from)?;
            Err(RotateError::Cloned { owed })
        }
        (_, true) => Err(RotateError::NotCloned),
        (_, false) => rotate_in_place(ledger, rt, &selector).map(|fresh| RotateOutcome {
            fresh,
            abandoned: None,
        }),
    }
}

/// Replaces `name` in `home` atomically with `text` (mode `0600`).
fn replace_private_file(home: &Path, name: &str, text: &str) -> Result<(), RotateError> {
    let staged = home.join(format!("{name}.new"));
    let _ = std::fs::remove_file(&staged);
    publish_new(&staged, text).map_err(|e| RotateError::Io(e.to_string()))?;
    std::fs::rename(&staged, home.join(name)).map_err(|e| RotateError::Io(e.to_string()))
}

/// The clone path: no registration, no client, no connector call, no drain.
/// Every step is safe to repeat and the binding is written last, so a crash
/// anywhere leaves the directory still detected as a copy and a re-run
/// converges.
fn abandon_copied(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    home: &Path,
) -> Result<RotateOutcome, RotateError> {
    let now = rt.now();
    let id =
        read_trimmed(&home.join(INSTALLATION_FILE)).map_err(|e| RotateError::Io(e.to_string()))?;
    if Uuid::parse_str(&id).is_err() {
        return Err(RotateError::Registration(
            "installation_id_invalid".to_string(),
        ));
    }
    // A reserve a crash left `pending` becomes in-doubt and its local hold is
    // released, exactly as at start-up.
    ledger.recover_pending_enterprise_ops(now).map_err(op_err)?;
    // A live hold the authority acknowledged under the old id would settle
    // under it and never be found again: expire it (prompt rows kept).
    for op in ledger
        .enterprise_reserve_ops_in_state(&id, EnterpriseOpState::Acked)
        .map_err(SharedBudgetError::from)?
    {
        let Some(hold) = op
            .reservation_id
            .map(|rid| ledger.get_shared_reservation(rid))
            .transpose()
            .map_err(SharedBudgetError::from)?
            .flatten()
        else {
            continue;
        };
        if hold.state == ReservationState::Active {
            ledger
                .expire_shared_hold(hold.id, now)
                .map_err(SharedBudgetError::from)?;
        }
    }
    let abandoned = ledger
        .abandon_enterprise_installation(&id, now)
        .map_err(op_err)?;
    // The lane key is the HMAC key of every lane_ref the authority saw under
    // the old id: the copy must not reproduce them.
    replace_private_file(
        home,
        LANE_KEY_FILE,
        &format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()),
    )?;
    let fresh = Uuid::new_v4().to_string();
    replace_private_file(home, INSTALLATION_FILE, &fresh)?;
    *rt.enterprise()
        .active
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    crate::enterprise_binding::write_binding(home).map_err(|e| RotateError::Io(e.to_string()))?;
    Ok(RotateOutcome {
        fresh,
        abandoned: Some(abandoned),
    })
}

fn rotate_in_place(
    ledger: &mut LedgerStore,
    rt: &SharedBudgetRuntime,
    selector: &EnterpriseSelector,
) -> Result<String, RotateError> {
    let mut guard = prepare(rt.enterprise(), state_dir(rt).as_deref(), selector, true)
        .map_err(|d| RotateError::Registration(d.detail))?;
    let now = rt.now();
    let active = active_mut(&mut guard);
    ensure_mode(active, ledger, now)?;
    let id = active.installation_id.clone();
    // Rotation runs with the daemon down, so nothing else recovers a reserve a
    // crash left `pending` (journalled, answer unknown). Recover it exactly as
    // start-up does, so the drain below resolves it with `get` then `release`
    // instead of leaving a hold at the authority under an id nobody will use.
    ledger.recover_pending_enterprise_ops(now).map_err(op_err)?;
    // A live hold booked under this id would settle under it, and a rotated
    // daemon would never find it again: refuse until none is active.
    for op in ledger
        .enterprise_reserve_ops_in_state(&id, EnterpriseOpState::Acked)
        .map_err(SharedBudgetError::from)?
    {
        let Some(hold) = op
            .reservation_id
            .map(|rid| ledger.get_shared_reservation(rid))
            .transpose()
            .map_err(SharedBudgetError::from)?
            .flatten()
        else {
            continue;
        };
        if hold.state == ReservationState::Active {
            return Err(RotateError::Undrained(
                "an active hold is still booked under this installation id",
            ));
        }
    }
    // Ignores backoff: a far-future instant makes every owed op due.
    let horizon = now + time::Duration::days(3650);
    let mut drained = false;
    for _ in 0..MAX_DRAIN_PASSES {
        let report = reconcile_active(active, ledger, now, Budget::new(STARTUP_DRAIN_CALLS, None))?;
        let owed = !ledger
            .enterprise_reserve_ops_in_state(&id, EnterpriseOpState::InDoubt)
            .map_err(SharedBudgetError::from)?
            .is_empty()
            || !ledger
                .enterprise_mirror_backlog(&id, horizon, 1)
                .map_err(SharedBudgetError::from)?
                .is_empty();
        if !owed {
            drained = true;
            break;
        }
        if report.calls == 0 {
            return Err(RotateError::Undrained(
                "authority unreachable or backing off",
            ));
        }
    }
    if !drained {
        return Err(RotateError::Undrained("too many passes"));
    }
    // An orphan expiry is never mirrored, but a later record may still
    // supersede it; that needs the same id, so refuse while one is open.
    if ledger
        .enterprise_orphan_expiries(&id, now)
        .map_err(SharedBudgetError::from)?
        .count
        > 0
    {
        return Err(RotateError::Undrained(
            "an expired hold is not yet settled or superseded",
        ));
    }
    // Turning the mode off makes the ledger's final charge tag. Anything it
    // tags now was booked after the drain above and would be owed under the
    // old id, never mirrored once the id changes: refuse and leave the id.
    let late = ledger
        .set_enterprise_mode(&id, false, now)
        .map_err(op_err)?;
    if late > 0 {
        return Err(RotateError::Undrained(
            "a charge was booked after the drain; run the rotation again",
        ));
    }
    let fresh = Uuid::new_v4().to_string();
    let home = state_dir(rt)
        .map(|d| d.join(HOME_DIR_NAME))
        .ok_or_else(|| RotateError::Io("no state directory".to_string()))?;
    replace_private_file(&home, INSTALLATION_FILE, &fresh)?;
    *guard = None;
    Ok(fresh)
}

/// Whether the registration is usable, for a status surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectorState {
    Ready,
    /// Missing, disabled, unapproved or unreadable; the cause code.
    Unusable(String),
    /// An admission or reconcile holds the runtime; nothing was read.
    Busy,
}

/// A read-only view for the status and CLI slices (P8, P9). Ledger and
/// memory only: it never spawns the connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnterpriseSnapshot {
    pub registration_id: String,
    pub connector_state: ConnectorState,
    pub installation_id: Option<String>,
    pub breaker_open: bool,
    pub consecutive_failures: u32,
    /// The cached authority balance and its age in whole seconds.
    pub balance: Option<(CachedBalance, u64)>,
    /// In-doubt reserves awaiting `get` then `release`.
    pub unresolved_reserves: usize,
    /// Mirror ops (settle, release, charge) still owed to the authority.
    pub mirror_backlog: usize,
    /// Age of the oldest backlog item that already has a journalled op; an
    /// item not yet journalled has no recorded age.
    pub mirror_backlog_oldest_age_secs: Option<u64>,
    /// Backlog items with no journalled op yet, whose age is not recorded.
    pub mirror_backlog_unjournalled: usize,
    /// The registration's `max_staleness_secs`, when it could be resolved.
    pub max_staleness_secs: Option<u64>,
    /// Ops the authority refused for good (`unsynced_conflict`).
    pub rejected_ops: usize,
    pub rejected_by_code: BTreeMap<String, u64>,
    pub in_doubt_by_code: BTreeMap<String, u64>,
    /// Live acked holds whose local lease has elapsed.
    pub lease_lapsed_holds: usize,
    pub orphan_expiries: OrphanExpiries,
}

/// The enterprise status, or `None` when no valid block is in force.
pub fn snapshot(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
) -> Result<Option<EnterpriseSnapshot>, SharedBudgetError> {
    let Some(selector) = selector_of(&rt.effective().state) else {
        return Ok(None);
    };
    let now = rt.now();
    let guard = match prepare_with(
        rt.enterprise(),
        state_dir(rt).as_deref(),
        &selector,
        false,
        false,
    ) {
        Ok(guard) => guard,
        Err(denial) => {
            let busy = denial.detail == RUNTIME_BUSY;
            return Ok(Some(EnterpriseSnapshot {
                registration_id: selector.registration_id,
                connector_state: if busy {
                    ConnectorState::Busy
                } else {
                    ConnectorState::Unusable(denial.detail)
                },
                installation_id: None,
                breaker_open: false,
                consecutive_failures: 0,
                balance: None,
                unresolved_reserves: 0,
                mirror_backlog: 0,
                mirror_backlog_oldest_age_secs: None,
                mirror_backlog_unjournalled: 0,
                max_staleness_secs: None,
                rejected_ops: 0,
                rejected_by_code: BTreeMap::new(),
                in_doubt_by_code: BTreeMap::new(),
                lease_lapsed_holds: 0,
                orphan_expiries: OrphanExpiries::default(),
            }));
        }
    };
    let active = active_ref(&guard);
    // Metadata reads only. An untrusted connector is unusable, but the counts
    // owed to the authority stay visible.
    let connector_state =
        match corporate_budget::trust::check_registration(active.client.registration()) {
            Ok(()) => ConnectorState::Ready,
            Err(refusal) => ConnectorState::Unusable(refusal.reason.denial_code().to_string()),
        };
    let id = &active.installation_id;
    let horizon = now + time::Duration::days(3650);
    let backlog = ledger.enterprise_mirror_backlog(id, horizon, usize::MAX)?;
    let in_doubt = ledger.enterprise_reserve_ops_in_state(id, EnterpriseOpState::InDoubt)?;
    let rejected = ledger.enterprise_rejected_ops(id)?;
    let oldest = backlog
        .iter()
        .filter_map(|item| item.op.as_ref())
        .map(|op| (now - op.created_at).whole_seconds().max(0) as u64)
        .max();
    Ok(Some(EnterpriseSnapshot {
        registration_id: selector.registration_id,
        connector_state,
        installation_id: Some(id.clone()),
        breaker_open: active.client.breaker().is_open(Instant::now()),
        consecutive_failures: active.client.breaker().consecutive_failures(),
        balance: active
            .balance
            .clone()
            .map(|b| (b.clone(), b.received.age_for_display().as_secs())),
        unresolved_reserves: in_doubt.len(),
        mirror_backlog: backlog.len(),
        mirror_backlog_oldest_age_secs: oldest,
        mirror_backlog_unjournalled: backlog.iter().filter(|item| item.op.is_none()).count(),
        max_staleness_secs: Some(active.client.registration().binding.max_staleness_secs),
        rejected_ops: rejected.len(),
        rejected_by_code: count_by_code(&rejected),
        in_doubt_by_code: count_by_code(&in_doubt),
        lease_lapsed_holds: ledger
            .enterprise_live_acked_reserve_ids(id, now)?
            .iter()
            .filter(|request_id| active.lease_elapsed(request_id))
            .count(),
        orphan_expiries: ledger.enterprise_orphan_expiries(id, now)?,
    }))
}

/// Ops counted by the stored code of their last error (`unknown` when none).
/// Codes are Libra's own fixed strings, bounded here regardless.
fn count_by_code(ops: &[EnterpriseOp]) -> BTreeMap<String, u64> {
    let mut counts = BTreeMap::new();
    for op in ops {
        let code = op
            .last_error_code
            .as_deref()
            .map_or_else(|| "unknown".to_string(), sanitize);
        *counts.entry(code).or_insert(0) += 1;
    }
    counts
}

/// `fresh`, `stale` or `unavailable` for a cached balance of `age_secs`.
fn freshness(age_secs: Option<u64>, max_staleness_secs: Option<u64>) -> &'static str {
    match (age_secs, max_staleness_secs) {
        (None, _) => "unavailable",
        (Some(age), Some(max)) if age > max => "stale",
        // Without a resolvable limit an answer cannot be called fresh.
        (Some(_), None) => "stale",
        _ => "fresh",
    }
}

/// [`snapshot`] as the wire type `Status` carries. Every string that came
/// from the connector or the operator's registration is sanitised and cut.
pub fn status_view(
    ledger: &LedgerStore,
    rt: &SharedBudgetRuntime,
) -> Result<Option<EnterpriseStatus>, SharedBudgetError> {
    let Some(snap) = snapshot(ledger, rt)? else {
        return Ok(None);
    };
    let (connector_state, connector_detail) = match &snap.connector_state {
        ConnectorState::Ready => ("ready", None),
        ConnectorState::Unusable(cause) => ("unusable", Some(sanitize(cause))),
        ConnectorState::Busy => ("busy", None),
    };
    let age = snap.balance.as_ref().map(|(_, age)| *age);
    Ok(Some(EnterpriseStatus {
        guarantee: SHARED_BUDGET_GUARANTEE_ENTERPRISE.to_string(),
        registration_id: sanitize(&snap.registration_id),
        connector_state: connector_state.to_string(),
        connector_detail,
        installation_id: snap.installation_id.as_deref().map(sanitize),
        breaker_open: snap.breaker_open,
        consecutive_failures: snap.consecutive_failures,
        freshness: freshness(age, snap.max_staleness_secs).to_string(),
        max_staleness_secs: snap.max_staleness_secs,
        balance: snap.balance.map(|(b, age_secs)| EnterpriseBalanceView {
            window_id: sanitize(&b.window_id),
            limit: b.limit,
            spent_settled: b.spent_settled,
            held_active: b.held_active,
            spent_other: b.spent_other,
            remaining: b.remaining,
            version: b.version,
            as_of: sanitize(&b.as_of),
            age_secs,
        }),
        unresolved_reserves: snap.unresolved_reserves as u64,
        mirror_backlog: snap.mirror_backlog as u64,
        mirror_backlog_oldest_age_secs: snap.mirror_backlog_oldest_age_secs,
        mirror_backlog_unjournalled: snap.mirror_backlog_unjournalled as u64,
        rejected_ops: snap.rejected_ops as u64,
        unsynced_conflict: snap.rejected_by_code.get("conflict").copied().unwrap_or(0),
        rejected_by_code: snap.rejected_by_code,
        in_doubt_by_code: snap.in_doubt_by_code,
        lease_lapsed_holds: snap.lease_lapsed_holds as u64,
        orphan_expiries: EnterpriseOrphanView {
            count: snap.orphan_expiries.count,
            oldest_age_secs: snap.orphan_expiries.oldest_age_secs,
            amount: snap.orphan_expiries.amount,
        },
    }))
}

/// How bad one [`DoctorCheck`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckLevel {
    Ok,
    Warn,
    Error,
}

/// One registration or identity check with the operator's next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheck {
    pub id: &'static str,
    pub level: CheckLevel,
    pub message: String,
}

fn check(id: &'static str, level: CheckLevel, message: impl Into<String>) -> DoctorCheck {
    DoctorCheck {
        id,
        level,
        message: message.into(),
    }
}

/// The operator step that (re)approves a registration after any change.
fn approve_hint(registration_id: &str) -> String {
    format!(
        "run `libra-governor corporate-budget approve {}`",
        sanitize(registration_id)
    )
}

/// Registration, identity-file and connector-digest checks for the block's
/// registration. Files and metadata only: it never spawns the connector and
/// never reads `lane_key` (only its mode). A check that cannot run says so
/// with a warning rather than passing.
pub fn doctor_checks(state_dir: &Path, registration_id: &str) -> Vec<DoctorCheck> {
    use corporate_budget::identity::{verify_identity, IdentityError};
    let mut out = Vec::new();
    let home = state_dir.join(HOME_DIR_NAME);
    let registration = match load_registrations(&home.join("registrations")) {
        Err(_) => {
            out.push(check(
                "enterprise_registration",
                CheckLevel::Error,
                format!(
                    "the registration directory is missing, unreadable or holds an invalid file, \
                     so every prompt is denied (config_invalid); fix or remove the bad file, then \
                     {}",
                    approve_hint(registration_id)
                ),
            ));
            None
        }
        Ok(all) => match all
            .into_iter()
            .find(|r| r.registration_id.as_str() == registration_id)
        {
            None => {
                out.push(check(
                    "enterprise_registration",
                    CheckLevel::Error,
                    format!(
                        "no registration \"{}\" in {}; every prompt is denied (config_invalid); \
                         add the registration file there, then {}",
                        sanitize(registration_id),
                        home.join("registrations").display(),
                        approve_hint(registration_id)
                    ),
                ));
                None
            }
            Some(r) if !r.enabled => {
                out.push(check(
                    "enterprise_registration",
                    CheckLevel::Error,
                    format!(
                        "the registration is disabled, so every prompt is denied (config_invalid); \
                         run `libra-governor corporate-budget enable {id}`, then `libra-governor \
                         corporate-budget approve {id}`",
                        id = sanitize(registration_id)
                    ),
                ));
                None
            }
            Some(r) if !r.approval.approved => {
                out.push(check(
                    "enterprise_registration",
                    CheckLevel::Error,
                    format!(
                        "the registration is not approved, so every prompt is denied \
                         (config_invalid); {}",
                        approve_hint(registration_id)
                    ),
                ));
                None
            }
            Some(r) => {
                out.push(check(
                    "enterprise_registration",
                    CheckLevel::Ok,
                    "the registration is present, enabled and approved",
                ));
                Some(r)
            }
        },
    };

    let registration_for_trust = registration.clone();
    out.push(match registration {
        None => check(
            "enterprise_connector_digest",
            CheckLevel::Warn,
            "not checked: there is no usable registration to measure",
        ),
        Some(r) => match verify_identity(&r) {
            Ok(()) => check(
                "enterprise_connector_digest",
                CheckLevel::Ok,
                "the connector executable, manifest, launch tuple and runtime files match the \
                 approval (measured from disk; the connector was not run)",
            ),
            Err(IdentityError::Io(..) | IdentityError::FileTooLarge(_)) => check(
                "enterprise_connector_digest",
                CheckLevel::Error,
                format!(
                    "the connector executable or a declared runtime file cannot be read, so \
                     every prompt is denied (approval drift); restore it, then {}",
                    approve_hint(registration_id)
                ),
            ),
            Err(_) => check(
                "enterprise_connector_digest",
                CheckLevel::Error,
                format!(
                    "the connector or its registration changed since approval, so every prompt \
                     is denied (approval drift); review the change, then {}",
                    approve_hint(registration_id)
                ),
            ),
        },
    });

    out.push(match &registration_for_trust {
        None => check(
            "enterprise_connector_trust",
            CheckLevel::Warn,
            "not checked: there is no usable registration to inspect",
        ),
        Some(r) => match corporate_budget::trust::check_registration(r) {
            Ok(()) => check(
                "enterprise_connector_trust",
                CheckLevel::Ok,
                "the connector and its runtime files, and every directory above them, are \
                 owned by root or you and not writable by others (metadata only; the connector \
                 was not run)",
            ),
            Err(refusal) => check(
                "enterprise_connector_trust",
                CheckLevel::Error,
                trust_message(&refusal, registration_id),
            ),
        },
    });

    out.extend(identity_checks(&home));
    out.push(binding_check(&home));
    out
}

fn binding_check(home: &Path) -> DoctorCheck {
    use crate::enterprise_binding::{binding_status, BindingStatus};
    const ID: &str = "enterprise_installation_binding";
    match binding_status(home) {
        BindingStatus::Bound => check(
            ID,
            CheckLevel::Ok,
            "the installation id is bound to this state directory",
        ),
        BindingStatus::Unbound if !home.join(INSTALLATION_FILE).exists() => check(
            ID,
            CheckLevel::Warn,
            "no installation binding yet; it is created with the installation id by the first \
             admission",
        ),
        BindingStatus::Unbound => check(
            ID,
            CheckLevel::Warn,
            "the installation id has no binding to this directory (created before bindings \
             existed); the next admission binds it",
        ),
        BindingStatus::Cloned => check(
            ID,
            CheckLevel::Error,
            "this state directory is a copy: the installation id belongs to the original, so \
             every prompt is denied (installation_cloned) and nothing is sent under it. Fix: \
             `libra-governor daemon stop`, then `libra-governor corporate-budget \
             rotate-installation-id --abandon-copied-ops` (the copied owed ops are abandoned, \
             never sent). First confirm the original is still running and keeps them: after a \
             restore or a move the original is gone, and those operations are lost",
        ),
        BindingStatus::Invalid => check(
            ID,
            CheckLevel::Error,
            "installation_binding is unreadable or malformed, so every prompt is denied \
             (installation_binding_invalid); only if you are certain this directory is the \
             original and not a copy of another, remove the file and the next admission \
             rebinds it (a copy would then send under the original's id)",
        ),
    }
}

/// Names the file or directory, the reason and the fix. The digests are
/// unchanged by a mode or owner fix, so no re-approval is needed.
fn trust_message(refusal: &corporate_budget::trust::Untrusted, registration_id: &str) -> String {
    use corporate_budget::trust::Subject;
    let what = match refusal.subject {
        Subject::Executable => "connector executable",
        Subject::RuntimeFile => "connector runtime file",
    };
    let place = match &refusal.dir {
        Some(dir) => format!(
            "directory {} above the {what} {}",
            sanitize_path(&dir.to_string_lossy()),
            sanitize_path(&refusal.path)
        ),
        None => format!("{what} {}", sanitize_path(&refusal.path)),
    };
    format!(
        "{place} fails the trust check ({}), so every prompt is denied (config_invalid) and the \
         connector is not run; fix the owner/mode, then `libra-governor corporate-budget verify \
         {}`",
        refusal.reason.as_str(),
        sanitize(registration_id)
    )
}

/// Control characters stripped from a path, without the display cut.
fn sanitize_path(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn identity_checks(home: &Path) -> Vec<DoctorCheck> {
    let mut out = Vec::new();
    for (id, name, strict) in [
        ("enterprise_installation_id", INSTALLATION_FILE, false),
        ("enterprise_lane_key", LANE_KEY_FILE, true),
    ] {
        out.push(match std::fs::symlink_metadata(home.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => check(
                id,
                CheckLevel::Warn,
                format!("{name} does not exist yet; it is created by the first admission"),
            ),
            Err(_) => check(
                id,
                CheckLevel::Error,
                format!(
                    "{name} cannot be inspected; check the permissions of {}",
                    home.display()
                ),
            ),
            Ok(meta) if !meta.is_file() => check(
                id,
                CheckLevel::Error,
                format!("{name} is not a regular file; remove it and restart the daemon"),
            ),
            Ok(meta) if meta.permissions().mode() & 0o077 != 0 => check(
                id,
                // The daemon refuses a group- or world-readable lane key; for
                // the installation id it is only a hygiene finding.
                if strict {
                    CheckLevel::Error
                } else {
                    CheckLevel::Warn
                },
                format!(
                    "{name} mode is {:o}, readable by other users; run `chmod 600 {}`{}",
                    meta.permissions().mode() & 0o777,
                    home.join(name).display(),
                    if strict {
                        " (until then every prompt is denied)"
                    } else {
                        ""
                    }
                ),
            ),
            Ok(_) => check(
                id,
                CheckLevel::Ok,
                format!("{name} exists with a private mode"),
            ),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    use corporate_budget::trust::TrustReason;
    use libra_governor_domain::{ChargeSource, PoolId, PrincipalId, QuotaUnit, LOCAL_BUDGET_OWNER};
    use libra_governor_ledger::{
        CapacitySource, EnterpriseReserveOutcome, ExecutorAttribution, MeteredReserveRequest,
        SharedPoolReserveRequest,
    };

    const INSTALLATION: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn lease(wall_offset_back: Duration, secs: u64) -> Lease {
        Lease {
            sent: Stamp {
                mono: Instant::now(),
                wall: SystemTime::now() - wall_offset_back,
            },
            secs: Duration::from_secs(secs),
            aged: Duration::ZERO,
        }
    }

    #[test]
    fn a_young_lease_is_live() {
        assert!(lease(Duration::ZERO, 3_600).live());
    }

    #[test]
    fn the_wall_clock_counts_so_a_sleep_cannot_stretch_a_lease() {
        // The monotonic clock stopped during a sleep (it reads ~0 elapsed) but
        // the wall clock moved two hours: the one-hour lease has elapsed.
        assert!(!lease(Duration::from_secs(7_200), 3_600).live());
    }

    #[test]
    fn a_backward_wall_step_counts_the_lease_as_elapsed() {
        let stamp = Stamp {
            mono: Instant::now(),
            wall: SystemTime::now() + Duration::from_secs(7_200),
        };
        assert_eq!(stamp.age(), None);
        let lease = Lease {
            sent: stamp,
            secs: Duration::from_secs(3_600),
            aged: Duration::ZERO,
        };
        assert!(!lease.live());
    }

    #[test]
    fn an_old_cached_balance_by_the_wall_clock_is_stale_and_a_backward_step_is_unknown() {
        let old = Stamp {
            mono: Instant::now(),
            wall: SystemTime::now() - Duration::from_secs(600),
        };
        assert!(old.age().is_some_and(|age| age.as_secs() >= 600));
        let future = Stamp {
            mono: Instant::now(),
            wall: SystemTime::now() + Duration::from_secs(600),
        };
        assert_eq!(future.age(), None);
        // Display never panics or shows nothing across a backward step.
        let _ = future.age_for_display();
    }

    #[test]
    fn a_refused_journal_entry_is_counted_and_nothing_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let mut ledger = LedgerStore::open(dir.path().join("ledger.sqlite3")).unwrap();
        let now = OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000);
        let pool = PoolId("metered:local-budget/monthly-2026-11".to_string());
        ledger
            .ensure_pool(&pool, &QuotaUnit::UsdCents, 100_000, now)
            .unwrap();
        let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
        let request_id = format!("{INSTALLATION}:{}", Uuid::new_v4());
        let EnterpriseReserveOutcome::Granted { reservation, .. } = ledger
            .reserve_shared_with_enterprise_op(
                MeteredReserveRequest {
                    base: SharedPoolReserveRequest {
                        pool_id: &pool,
                        principal_id: &principal,
                        session_id: "s1",
                        amount: 1_000,
                        unit: &QuotaUnit::UsdCents,
                        idempotency_key: "k1",
                        now,
                        ttl_secs: 3_600,
                        attribution: ExecutorAttribution::main_executor(Some(
                            ChargeSource::TurnHold,
                        )),
                    },
                    session_cap: None,
                    capacity_source: CapacitySource::LocalConfigured { cap: 100_000 },
                },
                None,
                INSTALLATION,
                &request_id,
            )
            .unwrap()
        else {
            panic!("expected a journalled grant");
        };
        // A settle for 300 is already journalled and unfinished ...
        ledger
            .ensure_enterprise_mirror_op(
                NewMirrorOp {
                    request_id: "journal-first",
                    installation_id: INSTALLATION,
                    kind: EnterpriseOpKind::Settle,
                    reservation_id: reservation.id,
                    amount: 300,
                    basis: None,
                },
                now,
            )
            .unwrap();
        // ... so a backlog item claiming 400 with no op is refused by the
        // journal: counted, and no op is returned to send.
        let item = MirrorBacklogItem {
            kind: EnterpriseOpKind::Settle,
            reservation_id: reservation.id,
            reserve_request_id: Some(request_id),
            amount: 400,
            usage_known: Some(true),
            op: None,
            seq: Some(2),
            basis: None,
        };
        let mut report = ReconcileReport::default();
        let op = journal_mirror_op(&mut ledger, INSTALLATION, &item, now, &mut report).unwrap();
        assert!(op.is_none());
        assert_eq!(report.refused, 1);
        assert_eq!(report.calls, 0);
    }

    #[test]
    fn status_view_does_not_wait_for_a_busy_runtime() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("shared-budget.json"),
            r#"{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC","turn_hold_usd_cents":1000,"enterprise":{"registration_id":"acme"}}"#,
        )
        .unwrap();
        let rt = SharedBudgetRuntime::load(dir.path());
        let ledger = LedgerStore::open_in_memory().unwrap();
        // What an admission holds across a connector call.
        let _held = rt.enterprise().active.lock().unwrap();
        let started = Instant::now();
        let view = status_view(&ledger, &rt).unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(view.connector_state, "busy");
        assert_eq!(view.freshness, "unavailable");
        assert!(view.balance.is_none());
    }

    fn op_with_code(code: Option<&str>) -> EnterpriseOp {
        EnterpriseOp {
            request_id: "r".into(),
            installation_id: "i".into(),
            kind: EnterpriseOpKind::Settle,
            reservation_id: None,
            amount: 1,
            state: EnterpriseOpState::Rejected,
            attempts: 0,
            next_attempt_at: None,
            last_error_code: code.map(str::to_string),
            authority_version: None,
            seq: None,
            basis: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn ops_are_counted_by_a_bounded_code_class() {
        let counts = count_by_code(&[
            op_with_code(Some("conflict")),
            op_with_code(Some("conflict")),
            op_with_code(Some("request_fenced")),
            op_with_code(None),
            op_with_code(Some("\u{1b}[31mevil\u{7}")),
        ]);
        assert_eq!(counts.get("conflict"), Some(&2));
        assert_eq!(counts.get("request_fenced"), Some(&1));
        assert_eq!(counts.get("unknown"), Some(&1));
        assert_eq!(counts.get("[31mevil"), None);
        assert_eq!(counts.get("evil"), Some(&1));
    }

    #[test]
    fn freshness_follows_the_registration_limit() {
        assert_eq!(freshness(None, Some(300)), "unavailable");
        assert_eq!(freshness(Some(300), Some(300)), "fresh");
        assert_eq!(freshness(Some(301), Some(300)), "stale");
        assert_eq!(freshness(Some(1), None), "stale");
    }

    #[test]
    fn hmac_matches_the_rfc_4231_vector() {
        let mac = hmac_sha256(&[0x0b; 20], b"Hi There");
        assert_eq!(
            hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }

    #[test]
    fn hmac_hashes_a_key_longer_than_the_block() {
        // RFC 4231 test case 6: a 131-byte key.
        let mac = hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex(&mac),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn sanitize_strips_controls_and_escapes_and_cuts() {
        assert_eq!(sanitize("Eng\u{1b}[31mineering\u{7}"), "Engineering");
        assert_eq!(
            sanitize(&"x".repeat(100)).chars().count(),
            MAX_DISPLAY_CHARS
        );
    }

    #[test]
    fn failures_that_never_reached_the_connector_are_final() {
        assert_eq!(
            reserve_failure_state(&CallError::CircuitOpen {
                retry_in: Duration::ZERO
            }),
            EnterpriseOpState::Rejected
        );
        assert_eq!(
            reserve_failure_state(&CallError::Untrusted(TrustReason::WorldWritable)),
            EnterpriseOpState::Rejected
        );
        assert_eq!(
            reserve_failure_state(&CallError::Timeout),
            EnterpriseOpState::InDoubt
        );
        assert_eq!(
            reserve_failure_state(&CallError::Authority {
                code: ErrorCode::NotAuthorized,
                retry: Retry::Never
            }),
            EnterpriseOpState::Rejected
        );
    }

    #[test]
    fn denial_reasons_follow_the_section_5_table() {
        let unavailable = CallError::Authority {
            code: ErrorCode::Unavailable,
            retry: Retry::Later,
        };
        assert_eq!(
            denial_for(&unavailable).reason,
            SharedBudgetDenyReason::AuthorityUnavailable
        );
        let incompatible = CallError::Authority {
            code: ErrorCode::Incompatible,
            retry: Retry::Never,
        };
        assert_eq!(
            denial_for(&incompatible).reason,
            SharedBudgetDenyReason::ConfigInvalid
        );
        let rejected = CallError::Authority {
            code: ErrorCode::NotAuthorized,
            retry: Retry::Never,
        };
        assert_eq!(
            denial_for(&rejected).reason,
            SharedBudgetDenyReason::AuthorityDenied
        );
        let untrusted = CallError::Untrusted(TrustReason::GroupWritable);
        let denial = denial_for(&untrusted);
        assert_eq!(denial.reason, SharedBudgetDenyReason::ConfigInvalid);
        assert_eq!(denial.detail, "connector_untrusted:group_writable");
    }
}
