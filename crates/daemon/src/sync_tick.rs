//! In-process opt-in metadata-sync delivery (ADR-0028 D6/D9, HORO-2912).
//!
//! A background thread of the daemon, off the accept loop and off the
//! admission path. It opens its own short-lived ledger transactions and never
//! holds one across network I/O, so sync can neither block nor delay admission:
//! no response, error or outage reaches the accept loop, and when sync is off
//! (the default) a pass is one `SELECT`.
//!
//! This is the only file allowed to name the sync client (egress guard).

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use libra_governor_ledger::{LedgerError, LedgerStore, SyncDeliveryContext, SyncDisposition};
use libra_governor_sync_client as sc;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::log;
use crate::server::DaemonConfig;

/// Batches sent in one pass, so a deep backlog cannot monopolise the thread.
const MAX_BATCHES_PER_PASS: u32 = 8;
/// Consecutive `409`s before delivery pauses (ADR-0028 D9).
const CONFLICT_PAUSE_AFTER: u32 = 3;
/// The credential file lives next to the ledger, in the `0700` state dir.
const CREDENTIAL_RELATIVE: &str = "sync/credential";
/// The operator's extra trust anchors, next to the credential (ADR-0028 D11).
const CA_RELATIVE: &str = "sync/ca.pem";
/// Largest credential file accepted.
const MAX_CREDENTIAL_BYTES: u64 = 1024;

/// Cadence and test switches of the tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncTickConfig {
    /// Idle wake-up period; a pass with nothing to do costs one `SELECT`.
    pub interval: Duration,
    /// Dev/test only: permit plaintext loopback endpoints.
    pub allow_loopback_dev: bool,
}

impl Default for SyncTickConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(30),
            allow_loopback_dev: false,
        }
    }
}

/// One delivery transport; the real one is the sync client, tests script it.
pub trait BatchSender {
    fn send(
        &self,
        body: Vec<u8>,
        sent: &sc::SentBatch,
    ) -> Result<sc::BatchOutcome, sc::ClientError>;
}

impl BatchSender for sc::BlockingSyncClient {
    fn send(
        &self,
        body: Vec<u8>,
        sent: &sc::SentBatch,
    ) -> Result<sc::BatchOutcome, sc::ClientError> {
        self.post_batch(body, sent)
    }
}

/// What carries over between passes (in memory only).
#[derive(Debug, Default)]
pub struct TickState {
    conflict_streak: u32,
}

/// How one pass ended, for logs and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassEnd {
    NothingQueued,
    Delivered(u32),
    Backoff(&'static str),
    Paused(String),
}

fn pause_text(reason: &sc::PauseReason) -> String {
    match reason {
        sc::PauseReason::UnexpectedResponse(code) => format!("{}:{code}", reason.as_str()),
        other => other.as_str().to_string(),
    }
}

fn disposition(r: &sc::RecordResult) -> SyncDisposition {
    match r.status {
        sc::RecordStatus::Accepted => SyncDisposition::Accepted,
        sc::RecordStatus::Duplicate => SyncDisposition::Duplicate,
        sc::RecordStatus::Rejected => {
            SyncDisposition::Rejected(r.reason.clone().unwrap_or_else(|| "rejected".to_string()))
        }
        sc::RecordStatus::Conflict => SyncDisposition::Conflict,
    }
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn backoff(
    ledger: &mut LedgerStore,
    failures: u64,
    retry_after: Option<Duration>,
    now: OffsetDateTime,
    jitter: f64,
    why: &'static str,
) -> Result<PassEnd, LedgerError> {
    let n = u32::try_from(failures.saturating_add(1)).unwrap_or(u32::MAX);
    let delay = sc::backoff_delay(n, jitter, retry_after);
    let next = now + time::Duration::try_from(delay).unwrap_or(time::Duration::minutes(15));
    ledger.sync_note_failure(&rfc3339(next))?;
    Ok(PassEnd::Backoff(why))
}

fn pause(ledger: &mut LedgerStore, reason: &str) -> Result<PassEnd, LedgerError> {
    match ledger.sync_pause_delivery(reason) {
        // The operator paused or disabled sync while the request was in
        // flight: that decision stands, nothing to record.
        Ok(()) | Err(LedgerError::SyncState(_)) => {}
        Err(e) => return Err(e),
    }
    Ok(PassEnd::Paused(reason.to_string()))
}

/// One delivery pass for a due context. Pure of any socket: the transport is
/// the `sender`. Every D9 row is handled here.
pub fn run_pass(
    ledger: &mut LedgerStore,
    sender: &dyn BatchSender,
    state: &mut TickState,
    ctx: &SyncDeliveryContext,
    now: OffsetDateTime,
    jitter: f64,
) -> Result<PassEnd, LedgerError> {
    let mut delivered = 0u32;
    for _ in 0..MAX_BATCHES_PER_PASS {
        let Some(batch) = ledger.sync_lease_batch(sc::MAX_BATCH_RECORDS, sc::MAX_REQUEST_BYTES)?
        else {
            return Ok(if delivered > 0 {
                PassEnd::Delivered(delivered)
            } else {
                PassEnd::NothingQueued
            });
        };
        // The gap reported is read fresh: it is the delta since the last ack.
        let st = ledger.sync_state()?;
        let payloads: Vec<String> = batch.records.iter().map(|r| r.payload.clone()).collect();
        let sent_at = rfc3339(now);
        let built = match sc::build_batch(&sc::EnvelopeInput {
            installation_id: ctx.installation_id,
            batch_id: batch.batch_id,
            sent_at: &sent_at,
            field_set_digest: &ctx.approved_digest,
            records: &payloads,
            // Exactly the delta fixed when the lease was created: the control
            // plane keeps the first one it saw for a batch_id.
            gap_count: batch.gap_count,
            gap_since: batch.gap_since.as_deref(),
        }) {
            Ok(b) => b,
            Err(_) => return pause(ledger, "unexpected_response:envelope_invalid"),
        };
        let sent = sc::SentBatch {
            batch_id: batch.batch_id.to_string(),
            record_count: payloads.len(),
        };
        if built.body.len() > sc::MAX_REQUEST_BYTES {
            // Can never be sent as it is: dead-letter it (counted in the gap)
            // so delivery moves on instead of looping on it.
            ledger.sync_dead_letter_lease(&sent.batch_id, "request_too_large")?;
            continue;
        }
        match sender.send(built.body, &sent) {
            Ok(sc::BatchOutcome::Results(results)) => {
                let pairs: Vec<(String, SyncDisposition)> = results
                    .iter()
                    .filter_map(|r| {
                        batch
                            .records
                            .get(r.index)
                            .map(|rec| (rec.record_id.clone(), disposition(r)))
                    })
                    .collect();
                ledger.sync_ack_batch(&sent.batch_id, &pairs)?;
                state.conflict_streak = 0;
                delivered += 1;
            }
            Ok(sc::BatchOutcome::BatchConflict) => {
                state.conflict_streak += 1;
                ledger.sync_rebatch_after_conflict(&sent.batch_id)?;
                if state.conflict_streak >= CONFLICT_PAUSE_AFTER {
                    state.conflict_streak = 0;
                    return pause(ledger, "batch_conflict");
                }
            }
            Ok(sc::BatchOutcome::Retry {
                reason,
                retry_after,
                ..
            }) => {
                return backoff(
                    ledger,
                    st.consecutive_failures,
                    retry_after,
                    now,
                    jitter,
                    reason.as_str(),
                );
            }
            Ok(sc::BatchOutcome::Pause(reason)) => return pause(ledger, &pause_text(&reason)),
            Err(sc::ClientError::Runtime) => {
                return backoff(
                    ledger,
                    st.consecutive_failures,
                    None,
                    now,
                    jitter,
                    "runtime",
                );
            }
            Err(sc::ClientError::RequestTooLarge) => {
                ledger.sync_dead_letter_lease(&sent.batch_id, "request_too_large")?;
            }
            Err(_) => return pause(ledger, "unexpected_response:client_error"),
        }
    }
    Ok(PassEnd::Delivered(delivered))
}

/// Why the credential could not be used. Never carries its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialProblem {
    Missing,
    InsecureMode,
    Unusable,
}

/// Read `<state_dir>/sync/credential`. The path is opened with `O_NOFOLLOW`
/// and every check is on the OPEN descriptor (no check-then-open race): a
/// regular file, owned by the daemon's effective user, mode `0600` or
/// stricter, at most 1 KiB (an oversize file is rejected, not truncated). The
/// value is only ever handed to the client; it is never logged or placed in an
/// error.
pub fn read_credential(path: &Path) -> Result<sc::Credential, CredentialProblem> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                CredentialProblem::Missing
            } else {
                CredentialProblem::Unusable
            }
        })?;
    let meta = file.metadata().map_err(|_| CredentialProblem::Unusable)?;
    if !meta.file_type().is_file()
        || meta.len() > MAX_CREDENTIAL_BYTES
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(CredentialProblem::Unusable);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(CredentialProblem::InsecureMode);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| CredentialProblem::Unusable)?;
    if text.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(CredentialProblem::Unusable);
    }
    sc::Credential::new(text.trim()).map_err(|_| CredentialProblem::Unusable)
}

/// The few daemon paths the tick needs (the daemon config itself is not
/// `Clone` and the tick must not keep a borrow of it).
#[derive(Debug, Clone)]
struct TickPaths {
    ledger_path: PathBuf,
    log_path: PathBuf,
}

/// Where the sync credential lives for the ledger at `ledger_path`:
/// `<state dir>/sync/credential`.
pub fn credential_path_for(ledger_path: &Path) -> PathBuf {
    ledger_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(CREDENTIAL_RELATIVE)
}

fn credential_path(paths: &TickPaths) -> PathBuf {
    credential_path_for(&paths.ledger_path)
}

/// Why a credential could not be stored. Never carries the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialWriteError {
    /// Not visible ASCII without whitespace, or empty or over 512 bytes.
    Invalid,
    Io,
}

/// Store the credential for the ledger at `ledger_path`: the `sync` directory
/// is `0700`, the file is created exclusively as a temporary `0600` file with
/// `O_NOFOLLOW` and renamed into place, so a reader never sees a partial or
/// loosely permissioned file. The value is never logged or placed in an error.
pub fn write_credential(ledger_path: &Path, value: &str) -> Result<(), CredentialWriteError> {
    sc::Credential::new(value).map_err(|_| CredentialWriteError::Invalid)?;
    write_private_file(&credential_path_for(ledger_path), value.as_bytes())
}

/// Create the `0700` directory of `path` and atomically replace `path` with a
/// `0600` file holding `bytes` (exclusive `O_NOFOLLOW` temporary file, fsync,
/// rename).
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), CredentialWriteError> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let dir = path.parent().ok_or(CredentialWriteError::Io)?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .map_err(|_| CredentialWriteError::Io)?;
    let tmp = dir.join(format!(".sync-file.{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            f.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(CredentialWriteError::Io);
    }
    Ok(())
}

/// Delete the stored credential (idempotent: absent is success).
pub fn remove_credential(ledger_path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(credential_path_for(ledger_path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether a credential the daemon could use is stored: the same file checks
/// as [`read_credential`] (not a symlink, a regular file, owned by the
/// effective user, mode `0600` or stricter, at most 1 KiB) without reading the
/// value. `O_NONBLOCK` keeps a FIFO planted at the path from blocking the open.
pub fn credential_present(ledger_path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;

    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(credential_path_for(ledger_path))
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    meta.file_type().is_file()
        && meta.len() <= MAX_CREDENTIAL_BYTES
        && meta.uid() == rustix::process::geteuid().as_raw()
        && meta.mode() & 0o077 == 0
}

/// Check a credential value against the rules the sync client applies (visible
/// ASCII, no whitespace, at most 512 bytes) without storing or logging it, so
/// a caller can refuse a bad value before touching any other state.
pub fn validate_credential(value: &str) -> Result<(), CredentialWriteError> {
    sc::Credential::new(value)
        .map(|_| ())
        .map_err(|_| CredentialWriteError::Invalid)
}

/// Where the operator's extra trust anchors live: `<state dir>/sync/ca.pem`.
pub fn ca_path_for(ledger_path: &Path) -> PathBuf {
    ledger_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(CA_RELATIVE)
}

/// Why a `--ca-file` was refused at enrolment. Never carries file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaSourceProblem {
    /// Could not be opened or read (including a symlink).
    Unreadable,
    /// Not a regular file.
    NotRegular,
    /// The content is not an acceptable CA bundle.
    Invalid(sc::CaError),
}

/// Read the operator's CA file once, at enrolment: a regular file (no symlink),
/// at most [`sc::MAX_CA_PEM_BYTES`], then validated as certificates only. The
/// file is public material, so its owner and mode are not checked. Returns the
/// bytes to store and the SHA-256 fingerprint (hex) of each certificate.
pub fn read_ca_source(path: &Path) -> Result<(Vec<u8>, Vec<String>), CaSourceProblem> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| CaSourceProblem::Unreadable)?;
    let meta = file.metadata().map_err(|_| CaSourceProblem::Unreadable)?;
    if !meta.file_type().is_file() {
        return Err(CaSourceProblem::NotRegular);
    }
    if meta.len() > sc::MAX_CA_PEM_BYTES as u64 {
        return Err(CaSourceProblem::Invalid(sc::CaError::TooLarge));
    }
    let mut bytes = Vec::new();
    // One byte past the cap, so a file that grew after the stat is still caught.
    file.take(sc::MAX_CA_PEM_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CaSourceProblem::Unreadable)?;
    let certs = sc::parse_ca_pem(&bytes).map_err(CaSourceProblem::Invalid)?;
    let fingerprints = certs.iter().map(|d| sc::fingerprint_hex(d)).collect();
    // Store the re-armored certificates, never the operator's raw bytes.
    Ok((sc::canonical_pem(&certs), fingerprints))
}

/// Store validated CA bytes (see [`read_ca_source`]) as `<state dir>/sync/ca.pem`
/// with the credential file's guarantees: `0700` directory, `0600` file,
/// exclusive `O_NOFOLLOW` temporary file, atomic rename. The bytes are
/// validated again here, so a caller cannot store anything but certificates.
pub fn write_ca(ledger_path: &Path, pem: &[u8]) -> Result<(), CredentialWriteError> {
    let certs = sc::parse_ca_pem(pem).map_err(|_| CredentialWriteError::Invalid)?;
    write_private_file(&ca_path_for(ledger_path), &sc::canonical_pem(&certs))
}

/// Delete the stored CA bundle (idempotent: absent is success).
pub fn remove_ca(ledger_path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(ca_path_for(ledger_path)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The DER certificates of `<state dir>/sync/ca.pem` for the delivery tick.
/// Absent means no extra roots (`Ok(vec![])`). A present file gets the
/// credential file's checks (not a symlink, regular, owned by the effective
/// user, mode `0600` or stricter, at most [`sc::MAX_CA_PEM_BYTES`]) and must
/// still parse as certificates only; any failure is an error, never a silent
/// fall back to the default roots.
pub fn read_ca(path: &Path) -> Result<Vec<Vec<u8>>, CredentialProblem> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(CredentialProblem::Unusable),
    };
    let meta = file.metadata().map_err(|_| CredentialProblem::Unusable)?;
    if !meta.file_type().is_file()
        || meta.len() > sc::MAX_CA_PEM_BYTES as u64
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(CredentialProblem::Unusable);
    }
    if meta.mode() & 0o077 != 0 {
        return Err(CredentialProblem::InsecureMode);
    }
    let mut bytes = Vec::new();
    file.take(sc::MAX_CA_PEM_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| CredentialProblem::Unusable)?;
    sc::parse_ca_pem(&bytes).map_err(|_| CredentialProblem::Unusable)
}

/// SHA-256 fingerprints (hex) of the usable extra trust anchors stored for the
/// ledger at `ledger_path`; empty when none is stored or the file is unusable.
pub fn ca_fingerprints(ledger_path: &Path) -> Vec<String> {
    read_ca(&ca_path_for(ledger_path))
        .map(|certs| certs.iter().map(|d| sc::fingerprint_hex(d)).collect())
        .unwrap_or_default()
}

fn build_sender(
    ctx: &SyncDeliveryContext,
    credential: sc::Credential,
    extra_roots: Vec<Vec<u8>>,
    allow_loopback_dev: bool,
) -> Result<sc::BlockingSyncClient, sc::ClientError> {
    let endpoint = sc::Endpoint::parse(&ctx.endpoint, allow_loopback_dev)?;
    let mut cfg = sc::ClientConfig::new(endpoint, credential);
    cfg.allow_private_network = ctx.allow_private_network;
    cfg.allow_loopback_dev = allow_loopback_dev;
    cfg.extra_roots = extra_roots;
    sc::BlockingSyncClient::new(cfg)
}

/// One scheduled wake-up: a no-op unless sync is active and due.
fn pass(
    paths: &TickPaths,
    tick: &SyncTickConfig,
    ledger: &mut LedgerStore,
    state: &mut TickState,
) -> Result<(), LedgerError> {
    let now = OffsetDateTime::now_utc();
    let Some(ctx) = ledger.sync_delivery_due(now)? else {
        return Ok(());
    };
    // A build whose field set differs from the approved one never sends under
    // the old consent (ADR-0028 D10): the installation pauses until the
    // operator approves the new digest. Only reached while sync is active and
    // due, so a sync-off pass stays one `SELECT`. Sync state only; admission is
    // untouched.
    if ledger.sync_pause_if_schema_changed()? {
        log::append_line(
            &paths.log_path,
            "sync: field set changed; paused until `sync approve --expect <digest>`",
        );
        return Ok(());
    }
    // Idle outbox: touch neither the credential nor the network stack, and
    // leave the failure/backoff state alone.
    if !ledger.sync_delivery_work_pending()? {
        return Ok(());
    }
    let note = |ledger: &mut LedgerStore, why: &'static str| -> Result<(), LedgerError> {
        log::append_line(&paths.log_path, &format!("sync: delivery deferred ({why})"));
        backoff(
            ledger,
            ctx.consecutive_failures,
            None,
            now,
            sc::jitter_unit(),
            why,
        )
        .map(|_| ())
    };
    let credential = match read_credential(&credential_path(paths)) {
        Ok(c) => c,
        Err(CredentialProblem::Missing) => return note(ledger, "credential_missing"),
        Err(CredentialProblem::InsecureMode) => return note(ledger, "credential_insecure_mode"),
        Err(CredentialProblem::Unusable) => return note(ledger, "credential_unusable"),
    };
    // An enrolled CA that is present but insecure or unusable defers delivery;
    // it never falls back to the default roots. (An absent file means none was
    // enrolled or it was removed: the default roots alone can only trust less.)
    let extra_roots = match read_ca(&ca_path_for(&paths.ledger_path)) {
        Ok(roots) => roots,
        Err(CredentialProblem::InsecureMode) => return note(ledger, "ca_insecure_mode"),
        Err(_) => return note(ledger, "ca_unusable"),
    };
    let sender = match build_sender(&ctx, credential, extra_roots, tick.allow_loopback_dev) {
        Ok(s) => s,
        Err(_) => return note(ledger, "client_unavailable"),
    };
    let end = run_pass(ledger, &sender, state, &ctx, now, sc::jitter_unit())?;
    match end {
        PassEnd::Paused(reason) => log::append_line(
            &paths.log_path,
            &format!("sync: delivery paused ({reason})"),
        ),
        PassEnd::Backoff(why) => log::append_line(
            &paths.log_path,
            &format!("sync: delivery will retry ({why})"),
        ),
        PassEnd::Delivered(_) | PassEnd::NothingQueued => {}
    }
    Ok(())
}

/// Dropping the handle stops the thread.
pub struct SyncTickHandle {
    _shutdown: Sender<()>,
}

/// Start the tick. `None` when the thread cannot be spawned (sync then simply
/// does not deliver; admission is unaffected).
pub fn start(config: &DaemonConfig, tick: SyncTickConfig) -> Option<SyncTickHandle> {
    if tick.interval.is_zero() {
        return None;
    }
    let paths = TickPaths {
        ledger_path: config.ledger_path.clone(),
        log_path: config.log_path.clone(),
    };
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("libra-sync-tick".to_string())
        .spawn(move || run(&paths, &tick, &rx))
        .ok()?;
    Some(SyncTickHandle { _shutdown: tx })
}

fn run(paths: &TickPaths, tick: &SyncTickConfig, shutdown: &Receiver<()>) {
    let mut state = TickState::default();
    let mut ledger: Option<LedgerStore> = None;
    loop {
        if !matches!(
            shutdown.recv_timeout(tick.interval),
            Err(RecvTimeoutError::Timeout)
        ) {
            log::append_line(&paths.log_path, "sync: tick stopped");
            return;
        }
        if ledger.is_none() {
            ledger = LedgerStore::open(&paths.ledger_path).ok();
        }
        let Some(l) = ledger.as_mut() else { continue };
        // A panic in one pass must not end delivery for the life of the
        // daemon: log a fixed line (never the payload, which could hold
        // anything) and start over with a fresh connection and state.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pass(paths, tick, l, &mut state)
        }));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                log::append_line(&paths.log_path, &format!("sync: tick error ({e})"));
                ledger = None;
            }
            Err(_) => {
                log::append_line(&paths.log_path, "sync: tick pass panicked; continuing");
                ledger = None;
                state = TickState::default();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use libra_governor_domain::{
        CompletionContract, CompletionCriterion, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
        ResourceAmount, TaskIdentity,
    };
    use libra_governor_ledger::{SyncApproval, SyncLifecycle};
    use uuid::Uuid;

    /// Scripted transport: pops one canned outcome per send and records bodies.
    struct Script {
        outcomes: RefCell<VecDeque<Result<sc::BatchOutcome, sc::ClientError>>>,
        bodies: RefCell<Vec<Vec<u8>>>,
    }

    impl Script {
        fn new(outcomes: Vec<Result<sc::BatchOutcome, sc::ClientError>>) -> Self {
            Self {
                outcomes: RefCell::new(outcomes.into()),
                bodies: RefCell::default(),
            }
        }
    }

    impl BatchSender for Script {
        fn send(
            &self,
            body: Vec<u8>,
            _sent: &sc::SentBatch,
        ) -> Result<sc::BatchOutcome, sc::ClientError> {
            self.bodies.borrow_mut().push(body);
            self.outcomes
                .borrow_mut()
                .pop_front()
                .expect("an unexpected extra send")
        }
    }

    fn at(secs: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(secs)
    }

    /// Close one new task with a receipt of `tokens` at second `secs`.
    fn close_task(s: &mut LedgerStore, tokens: u64, secs: i64) {
        let id = TaskIdentity::new(None);
        s.insert_task(&id, at(0)).unwrap();
        let c = CompletionContract::first(vec![CompletionCriterion::required("c")]);
        s.insert_contract(id.id, &c, at(0)).unwrap();
        let plan = ExecutionPlan::new(id.id, c.revision, None, at(0));
        s.insert_plan(&plan).unwrap();
        let r = ExecutionReceipt::new(
            id.id,
            c.revision,
            plan.id,
            60,
            vec![ResourceAmount::Tokens(tokens)],
            ExecutionOutcome::Unknown,
            at(secs),
        )
        .with_provider(Some("claude-code".into()));
        s.insert_receipt(&r).unwrap();
    }

    /// A fresh random enrolment salt, as a real enrolment draws one.
    fn random_salt() -> [u8; 32] {
        let (first, second) = (Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes());
        std::array::from_fn(|i| if i < 16 { first[i] } else { second[i - 16] })
    }

    fn store(n: u64) -> LedgerStore {
        let mut s = LedgerStore::open_in_memory().unwrap();
        s.sync_enroll(
            Uuid::new_v4(),
            random_salt(),
            "https://sync.example.test",
            false,
        )
        .unwrap();
        s.sync_approve(
            &libra_governor_domain::sync_record::field_set_digest(),
            &SyncApproval {
                local_pool_id: "metered:local-budget/monthly".into(),
                canonical_policy: b"{}".to_vec(),
                member_alias: None,
                pricing_version: "p".into(),
            },
        )
        .unwrap();
        for i in 0..n {
            close_task(&mut s, 10 + i, i as i64);
        }
        s
    }

    fn ctx(s: &LedgerStore) -> SyncDeliveryContext {
        s.sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .unwrap()
    }

    fn all(n: usize, status: sc::RecordStatus, reason: Option<&str>) -> sc::BatchOutcome {
        sc::BatchOutcome::Results(
            (0..n)
                .map(|index| sc::RecordResult {
                    index,
                    record_id: None,
                    status,
                    reason: reason.map(str::to_string),
                })
                .collect(),
        )
    }

    fn run_once(s: &mut LedgerStore, script: &Script, st: &mut TickState) -> PassEnd {
        let c = ctx(s);
        run_pass(s, script, st, &c, OffsetDateTime::now_utc(), 1.0).unwrap()
    }

    #[test]
    fn sync_off_does_nothing_and_a_pass_is_not_due() {
        let s = LedgerStore::open_in_memory().unwrap();
        assert!(s
            .sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .is_none());
    }

    #[test]
    fn accepted_and_duplicate_records_are_acked_and_removed() {
        let mut s = store(3);
        let script = Script::new(vec![Ok(all(3, sc::RecordStatus::Accepted, None))]);
        let end = run_once(&mut s, &script, &mut TickState::default());
        assert_eq!(end, PassEnd::Delivered(1));
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        let mut s = store(2);
        let script = Script::new(vec![Ok(all(2, sc::RecordStatus::Duplicate, None))]);
        run_once(&mut s, &script, &mut TickState::default());
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        assert_eq!(s.sync_state().unwrap().duplicate_acked_count, 2);
    }

    #[test]
    fn rejected_and_conflicting_records_are_dead_lettered_and_counted_in_the_gap() {
        let mut s = store(2);
        let mixed = sc::BatchOutcome::Results(vec![
            sc::RecordResult {
                index: 0,
                record_id: None,
                status: sc::RecordStatus::Rejected,
                reason: Some("gj3_mismatch".into()),
            },
            sc::RecordResult {
                index: 1,
                record_id: None,
                status: sc::RecordStatus::Conflict,
                reason: Some("record_conflict".into()),
            },
        ]);
        run_once(
            &mut s,
            &Script::new(vec![Ok(mixed)]),
            &mut TickState::default(),
        );
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
        let dead = s.sync_dead_letter_counts().unwrap();
        assert_eq!(dead.get("gj3_mismatch"), Some(&1));
        assert_eq!(dead.get("record_conflict"), Some(&1));
        let st = s.sync_state().unwrap();
        assert_eq!((st.gap_count, st.record_conflict_count), (2, 1));
        // The loss is reported on the next batch and then cleared.
        close_task(&mut s, 5, 9);
        let script = Script::new(vec![Ok(all(1, sc::RecordStatus::Accepted, None))]);
        run_once(&mut s, &script, &mut TickState::default());
        let body: serde_json::Value = serde_json::from_slice(&script.bodies.borrow()[0]).unwrap();
        assert_eq!(body["sync_gap"]["count"], 2);
        assert!(body["sync_gap"]["since"].is_string());
        assert_eq!(s.sync_state().unwrap().gap_count, 0);
    }

    #[test]
    fn retryable_failures_back_off_keep_rows_and_never_pause() {
        for reason in [
            sc::RetryReason::ServerError,
            sc::RetryReason::RateLimited,
            sc::RetryReason::Timeout,
            sc::RetryReason::NetworkUnreachable,
        ] {
            let mut s = store(2);
            let out = sc::BatchOutcome::Retry {
                reason,
                retry_after: None,
                detail: Some("ingest_busy".into()),
            };
            let end = run_once(
                &mut s,
                &Script::new(vec![Ok(out)]),
                &mut TickState::default(),
            );
            assert_eq!(end, PassEnd::Backoff(reason.as_str()));
            let st = s.sync_state().unwrap();
            assert_eq!(st.state, SyncLifecycle::Active, "{reason:?}");
            assert_eq!(st.consecutive_failures, 1);
            assert!(st.next_retry_at.is_some());
            assert_eq!(s.sync_outbox_pending().unwrap(), 2);
            // Not due again until the backoff elapsed.
            assert!(s
                .sync_delivery_due(OffsetDateTime::now_utc())
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn a_retry_replays_the_same_batch_id_and_records() {
        let mut s = store(2);
        let retry = sc::BatchOutcome::Retry {
            reason: sc::RetryReason::ServerError,
            retry_after: None,
            detail: None,
        };
        let script = Script::new(vec![
            Ok(retry),
            Ok(all(2, sc::RecordStatus::Accepted, None)),
        ]);
        run_once(&mut s, &script, &mut TickState::default());
        // Force the backoff to elapse, then deliver again.
        s.sync_note_failure("1970-01-01T00:00:00Z").unwrap();
        let c = s
            .sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .unwrap();
        run_pass(
            &mut s,
            &script,
            &mut TickState::default(),
            &c,
            OffsetDateTime::now_utc(),
            1.0,
        )
        .unwrap();
        let bodies = script.bodies.borrow();
        let v = |b: &Vec<u8>| serde_json::from_slice::<serde_json::Value>(b).unwrap();
        assert_eq!(v(&bodies[0])["batch_id"], v(&bodies[1])["batch_id"]);
        assert_eq!(v(&bodies[0])["records"], v(&bodies[1])["records"]);
        assert_eq!(s.sync_outbox_pending().unwrap(), 0);
    }

    #[test]
    fn a_409_rebatches_under_a_fresh_batch_id_and_pauses_after_three() {
        let mut s = store(2);
        let script = Script::new(vec![
            Ok(sc::BatchOutcome::BatchConflict),
            Ok(sc::BatchOutcome::BatchConflict),
            Ok(sc::BatchOutcome::BatchConflict),
        ]);
        let mut st = TickState::default();
        let end = run_once(&mut s, &script, &mut st);
        assert_eq!(end, PassEnd::Paused("batch_conflict".into()));
        let ids: Vec<String> = script
            .bodies
            .borrow()
            .iter()
            .map(|b| {
                serde_json::from_slice::<serde_json::Value>(b).unwrap()["batch_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
        let state = s.sync_state().unwrap();
        assert_eq!(state.state, SyncLifecycle::PausedDelivery);
        assert_eq!(state.pause_reason.as_deref(), Some("batch_conflict"));
        assert_eq!(state.batch_conflict_count, 3);
        assert_eq!(s.sync_outbox_pending().unwrap(), 2);
    }

    #[test]
    fn a_conflict_streak_resets_after_a_success() {
        let mut s = store(1);
        let script = Script::new(vec![
            Ok(sc::BatchOutcome::BatchConflict),
            Ok(sc::BatchOutcome::BatchConflict),
            Ok(all(1, sc::RecordStatus::Accepted, None)),
        ]);
        let mut st = TickState::default();
        assert_eq!(run_once(&mut s, &script, &mut st), PassEnd::Delivered(1));
        assert_eq!(st.conflict_streak, 0);
    }

    #[test]
    fn pausing_responses_pause_with_the_vocabulary_reason_and_keep_rows() {
        let cases = [
            (sc::PauseReason::CredentialRejected, "credential_rejected"),
            (
                sc::PauseReason::InstallationMismatch,
                "installation_mismatch",
            ),
            (
                sc::PauseReason::SchemaVersionUnsupported,
                "schema_version_unsupported",
            ),
            (
                sc::PauseReason::FieldSetDigestRejected,
                "field_set_digest_rejected",
            ),
            (sc::PauseReason::RedirectRefused, "redirect_refused"),
            (sc::PauseReason::DestinationRefused, "destination_refused"),
            (
                sc::PauseReason::UnexpectedResponse("records_count_invalid".into()),
                "unexpected_response:records_count_invalid",
            ),
        ];
        for (reason, text) in cases {
            let mut s = store(2);
            let script = Script::new(vec![Ok(sc::BatchOutcome::Pause(reason))]);
            let end = run_once(&mut s, &script, &mut TickState::default());
            assert_eq!(end, PassEnd::Paused(text.to_string()));
            let st = s.sync_state().unwrap();
            assert_eq!(st.state, SyncLifecycle::PausedDelivery);
            assert_eq!(st.pause_reason.as_deref(), Some(text));
            assert_eq!(s.sync_outbox_pending().unwrap(), 2);
            // Paused: nothing is due, and a later close is counted as a gap.
            assert!(s
                .sync_delivery_due(OffsetDateTime::now_utc())
                .unwrap()
                .is_none());
            let gap_before = s.sync_state().unwrap().gap_count;
            close_task(&mut s, 77, 50);
            assert_eq!(s.sync_state().unwrap().gap_count, gap_before + 1);
            assert_eq!(s.sync_outbox_pending().unwrap(), 2, "nothing new is queued");
        }
    }

    #[test]
    fn nothing_queued_sends_nothing() {
        let mut s = store(0);
        let script = Script::new(vec![]);
        assert_eq!(
            run_once(&mut s, &script, &mut TickState::default()),
            PassEnd::NothingQueued
        );
        assert!(script.bodies.borrow().is_empty());
    }

    #[test]
    fn a_deep_backlog_is_split_into_batches_of_at_most_100() {
        let mut s = store(150);
        let script = Script::new(vec![
            Ok(all(100, sc::RecordStatus::Accepted, None)),
            Ok(all(50, sc::RecordStatus::Accepted, None)),
        ]);
        let end = run_once(&mut s, &script, &mut TickState::default());
        assert_eq!(end, PassEnd::Delivered(2));
        let counts: Vec<usize> = script
            .bodies
            .borrow()
            .iter()
            .map(|b| {
                serde_json::from_slice::<serde_json::Value>(b).unwrap()["records"]
                    .as_array()
                    .unwrap()
                    .len()
            })
            .collect();
        assert_eq!(counts, [100, 50]);
    }

    #[test]
    fn the_wire_body_never_carries_a_credential_or_the_synthetic_marker() {
        let mut s = store(1);
        let script = Script::new(vec![Ok(all(1, sc::RecordStatus::Accepted, None))]);
        run_once(&mut s, &script, &mut TickState::default());
        let text = String::from_utf8(script.bodies.borrow()[0].clone()).unwrap();
        assert!(!text.contains("synthetic"));
        assert!(!text.to_lowercase().contains("bearer"));
    }

    #[cfg(unix)]
    #[test]
    fn the_credential_file_must_be_a_private_regular_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        assert_eq!(
            read_credential(&path).unwrap_err(),
            CredentialProblem::Missing
        );
        std::fs::write(&path, "tok-123\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_credential(&path).unwrap_err(),
            CredentialProblem::InsecureMode
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_credential(&path).is_ok());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(
            read_credential(&link).unwrap_err(),
            CredentialProblem::Unusable
        );
        std::fs::write(&path, "has space inside").unwrap();
        assert_eq!(
            read_credential(&path).unwrap_err(),
            CredentialProblem::Unusable
        );
        std::fs::write(&path, "").unwrap();
        assert_eq!(
            read_credential(&path).unwrap_err(),
            CredentialProblem::Unusable
        );
    }

    #[test]
    fn the_credential_problem_text_never_contains_the_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        std::fs::write(&path, "secret-value with space").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = read_credential(&path).unwrap_err();
        assert!(!format!("{err:?}").contains("secret-value"));
    }

    #[test]
    fn an_idle_outbox_leaves_the_failure_state_and_credential_alone() {
        // `pass` is private; its idle guard is the ledger check it relies on.
        let mut s = store(0);
        assert!(!s.sync_delivery_work_pending().unwrap());
        let before = s.sync_state().unwrap();
        let script = Script::new(vec![]);
        assert_eq!(
            run_once(&mut s, &script, &mut TickState::default()),
            PassEnd::NothingQueued
        );
        assert_eq!(s.sync_state().unwrap(), before);
    }

    #[test]
    fn a_replay_after_extra_losses_resends_the_first_gap() {
        let mut s = store(1);
        s.sync_pause().unwrap();
        close_task(&mut s, 31, 40); // one loss while paused
        s.sync_resume().unwrap();
        let retry = sc::BatchOutcome::Retry {
            reason: sc::RetryReason::ServerError,
            retry_after: None,
            detail: None,
        };
        let script = Script::new(vec![
            Ok(retry),
            Ok(all(1, sc::RecordStatus::Accepted, None)),
        ]);
        run_once(&mut s, &script, &mut TickState::default());
        // Another loss before the retry.
        s.sync_pause().unwrap();
        close_task(&mut s, 32, 41);
        s.sync_resume().unwrap();
        s.sync_note_failure("1970-01-01T00:00:00Z").unwrap();
        let c = s
            .sync_delivery_due(OffsetDateTime::now_utc())
            .unwrap()
            .unwrap();
        run_pass(
            &mut s,
            &script,
            &mut TickState::default(),
            &c,
            OffsetDateTime::now_utc(),
            1.0,
        )
        .unwrap();
        let gap = |b: &Vec<u8>| {
            serde_json::from_slice::<serde_json::Value>(b).unwrap()["sync_gap"]["count"].clone()
        };
        let bodies = script.bodies.borrow();
        assert_eq!(gap(&bodies[0]), 1);
        assert_eq!(gap(&bodies[1]), 1, "a replay resends the first gap");
        assert_eq!(s.sync_state().unwrap().gap_count, 1, "the later loss stays");
    }

    #[test]
    fn a_pause_response_after_the_operator_paused_does_not_error() {
        let mut s = store(1);
        s.sync_pause().unwrap();
        // Simulates a request that was in flight when the operator paused.
        let end = pause(&mut s, "credential_rejected").unwrap();
        assert_eq!(end, PassEnd::Paused("credential_rejected".into()));
        assert_eq!(
            s.sync_state().unwrap().state,
            SyncLifecycle::PausedByOperator
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_oversize_or_foreign_credential_file_is_rejected_not_truncated() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credential");
        std::fs::write(&path, "a".repeat(1025)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            read_credential(&path).unwrap_err(),
            CredentialProblem::Unusable
        );
        std::fs::write(&path, "a".repeat(1024)).unwrap();
        assert!(
            read_credential(&path).is_err(),
            "over the client's 512 limit"
        );
        std::fs::write(&path, "a".repeat(512)).unwrap();
        assert!(read_credential(&path).is_ok());
        // A directory is not a credential.
        assert_eq!(
            read_credential(dir.path()).unwrap_err(),
            CredentialProblem::Unusable
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_credential_stores_a_private_file_the_reader_accepts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        assert!(!credential_present(&ledger));
        write_credential(&ledger, "tok-abc-123").unwrap();
        assert!(credential_present(&ledger));
        let path = credential_path_for(&ledger);
        assert_eq!(path, dir.path().join("sync").join("credential"));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert!(read_credential(&path).is_ok());
        // Overwriting replaces it, and no temporary file is left behind.
        write_credential(&ledger, "tok-def-456").unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    }

    #[test]
    fn write_credential_refuses_an_unusable_value_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        for bad in ["", "has space", "line\nbreak", &"x".repeat(513)] {
            assert_eq!(
                write_credential(&ledger, bad).unwrap_err(),
                CredentialWriteError::Invalid
            );
        }
        assert!(!credential_present(&ledger));
        assert!(!dir.path().join("sync").exists());
    }

    #[test]
    fn remove_credential_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        remove_credential(&ledger).unwrap();
        write_credential(&ledger, "tok").unwrap();
        remove_credential(&ledger).unwrap();
        assert!(!credential_present(&ledger));
        remove_credential(&ledger).unwrap();
    }

    #[test]
    fn credential_present_applies_the_readers_file_checks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        let path = credential_path_for(&ledger);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // A private regular file counts.
        std::fs::write(&path, "tok").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(credential_present(&ledger));

        // A group/world-readable file is not usable.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!credential_present(&ledger));

        // An oversize file is not usable.
        std::fs::write(&path, "x".repeat(1025)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!credential_present(&ledger));
        std::fs::remove_file(&path).unwrap();

        // A symlink (even to a good file) is not followed.
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "tok").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(!credential_present(&ledger));
        std::fs::remove_file(&path).unwrap();

        // A directory is not a credential.
        std::fs::create_dir(&path).unwrap();
        assert!(!credential_present(&ledger));
    }

    #[test]
    fn validate_credential_matches_what_write_credential_accepts() {
        assert!(validate_credential("tok-1").is_ok());
        for bad in ["", "has space", "tab\there", "new\nline", "caf\u{e9}"] {
            assert_eq!(
                validate_credential(bad).unwrap_err(),
                CredentialWriteError::Invalid,
                "{bad:?}"
            );
        }
        assert!(validate_credential(&"x".repeat(512)).is_ok());
        assert!(validate_credential(&"x".repeat(513)).is_err());
    }

    // ---- operator CA bundle (ADR-0028 D11) ----

    const CA_A: &[u8] = include_bytes!("../../sync-client/tests/fixtures/test-ca-a.pem");
    const CA_B: &[u8] = include_bytes!("../../sync-client/tests/fixtures/test-ca-b.pem");

    /// A private-key labelled block assembled at run time (not a real key).
    fn key_pem() -> String {
        let marker = format!("{} KEY", "PRIVATE");
        format!("-----BEGIN {marker}-----\nAAAA\n-----END {marker}-----\n")
    }

    fn put(path: &Path, bytes: &[u8], mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_ca_source_must_be_a_regular_certificate_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("ca.pem");
        put(&good, CA_A, 0o644); // public material: its mode is not checked
        let (bytes, fingerprints) = read_ca_source(&good).unwrap();
        // Stored form is the canonical certificates-only PEM, never the raw file.
        let certs = sc::parse_ca_pem(CA_A).unwrap();
        assert_eq!(bytes, sc::canonical_pem(&certs));
        assert!(!String::from_utf8(bytes).unwrap().contains("TEST-ONLY"));
        assert_eq!(fingerprints.len(), 1);
        assert_eq!(fingerprints[0].len(), 64);

        let key = dir.path().join("key.pem");
        put(&key, key_pem().as_bytes(), 0o600);
        assert_eq!(
            read_ca_source(&key).unwrap_err(),
            CaSourceProblem::Invalid(sc::CaError::NotCertificatesOnly)
        );
        let empty = dir.path().join("empty.pem");
        put(&empty, b"", 0o600);
        assert_eq!(
            read_ca_source(&empty).unwrap_err(),
            CaSourceProblem::Invalid(sc::CaError::Empty)
        );
        let big = dir.path().join("big.pem");
        put(&big, &vec![b'x'; sc::MAX_CA_PEM_BYTES + 1], 0o600);
        assert_eq!(
            read_ca_source(&big).unwrap_err(),
            CaSourceProblem::Invalid(sc::CaError::TooLarge)
        );
        let link = dir.path().join("link.pem");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        assert_eq!(
            read_ca_source(&link).unwrap_err(),
            CaSourceProblem::Unreadable
        );
        assert_eq!(
            read_ca_source(&dir.path().join("missing.pem")).unwrap_err(),
            CaSourceProblem::Unreadable
        );
        assert_eq!(
            read_ca_source(dir.path()).unwrap_err(),
            CaSourceProblem::NotRegular
        );
    }

    #[test]
    fn write_ca_stores_a_private_file_the_reader_accepts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        assert!(read_ca(&ca_path_for(&ledger)).unwrap().is_empty());
        assert!(ca_fingerprints(&ledger).is_empty());

        write_ca(&ledger, &[CA_A, CA_B].concat()).unwrap();
        let path = ca_path_for(&ledger);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(read_ca(&path).unwrap().len(), 2);
        assert_eq!(ca_fingerprints(&ledger).len(), 2);
        // Replacing keeps one file.
        write_ca(&ledger, CA_A).unwrap();
        assert_eq!(ca_fingerprints(&ledger).len(), 1);
        remove_ca(&ledger).unwrap();
        remove_ca(&ledger).unwrap();
        assert!(ca_fingerprints(&ledger).is_empty());
    }

    #[test]
    fn write_ca_refuses_a_key_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("ledger.sqlite3");
        assert_eq!(
            write_ca(&ledger, key_pem().as_bytes()).unwrap_err(),
            CredentialWriteError::Invalid
        );
        assert_eq!(
            write_ca(&ledger, &[CA_A, key_pem().as_bytes()].concat()).unwrap_err(),
            CredentialWriteError::Invalid
        );
        assert!(!dir.path().join("sync").exists());
    }

    #[test]
    fn read_ca_rejects_a_loose_foreign_symlinked_or_garbage_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        put(&path, CA_A, 0o644);
        assert_eq!(read_ca(&path).unwrap_err(), CredentialProblem::InsecureMode);
        put(&path, b"garbage", 0o600);
        assert_eq!(read_ca(&path).unwrap_err(), CredentialProblem::Unusable);
        put(&path, key_pem().as_bytes(), 0o600);
        assert_eq!(read_ca(&path).unwrap_err(), CredentialProblem::Unusable);
        put(&path, &vec![b'x'; sc::MAX_CA_PEM_BYTES + 1], 0o600);
        assert_eq!(read_ca(&path).unwrap_err(), CredentialProblem::Unusable);
        put(&path, CA_A, 0o600);
        assert!(read_ca(&path).is_ok());
        let link = dir.path().join("link.pem");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(read_ca(&link).unwrap_err(), CredentialProblem::Unusable);
        // A bad file reports no usable fingerprint.
        put(&path, b"garbage", 0o600);
        let ledger = dir.path().join("ledger.sqlite3");
        std::fs::create_dir_all(dir.path().join("sync")).unwrap();
        std::fs::copy(&path, ca_path_for(&ledger)).unwrap();
        assert!(ca_fingerprints(&ledger).is_empty());
    }

    fn tick_cfg() -> SyncTickConfig {
        SyncTickConfig::default()
    }

    /// A pass that finds an enrolled CA insecure or unusable defers and never
    /// builds a client (so no network is touched).
    fn deferred_log(ca_bytes: &[u8], mode: u32) -> String {
        let dir = tempfile::tempdir().unwrap();
        let paths = TickPaths {
            ledger_path: dir.path().join("ledger.sqlite3"),
            log_path: dir.path().join("daemon.log"),
        };
        let mut s = store(1);
        write_credential(&paths.ledger_path, "tok").unwrap();
        put(&ca_path_for(&paths.ledger_path), ca_bytes, mode);
        pass(&paths, &tick_cfg(), &mut s, &mut TickState::default()).unwrap();
        std::fs::read_to_string(&paths.log_path).unwrap_or_default()
    }

    #[test]
    fn an_insecure_or_unusable_ca_defers_delivery_instead_of_falling_back() {
        let loose = deferred_log(CA_A, 0o644);
        assert!(loose.contains("ca_insecure_mode"), "{loose}");
        let bad = deferred_log(b"garbage", 0o600);
        assert!(bad.contains("ca_unusable"), "{bad}");
    }
}
