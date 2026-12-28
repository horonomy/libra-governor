//! `libra-governor sync ...`: the operator surface of the opt-in metadata sync
//! (ADR-0028 D6, HORO-2912). Thin by design: every rule (state machine,
//! digest check, endpoint validation, outbox) lives in the ledger, the
//! credential file helpers in the daemon, and the status document in
//! [`crate::sync_view`]. This file parses arguments, reads the credential from
//! stdin, and prints.
//!
//! Safety rules enforced here:
//! - nothing is sent or queued by any of these commands; sync stays off until
//!   `enroll` and then `approve --expect <digest>`;
//! - the credential is read from stdin only (never an argument), written to a
//!   `0600` file, and is never printed, logged or put in an error;
//! - `--allow-private-network` is refused without `--confirm-private-network`;
//! - `--ca-file` is validated (certificates only, bounded) before any state is
//!   touched and stored with the credential's guarantees;
//! - `disable` (which clears the queue) needs `--yes`.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use libra_governor_domain::sync_record::{self, canonical_json};
use libra_governor_ledger::{LedgerError, LedgerStore, SyncApproval};
use serde_json::{json, Value};
use uuid::Uuid;

const USAGE: &str = "\
Usage:
  libra-governor sync enroll --endpoint <https-url> --installation-id <uuid> --credential-stdin
                             [--allow-private-network --confirm-private-network]
                             [--ca-file <pem>]
  libra-governor sync approve --expect <field-set-digest> [--member-alias <alias>]
  libra-governor sync status [--json]
  libra-governor sync preview --json
  libra-governor sync pause
  libra-governor sync resume
  libra-governor sync disable --yes

Metadata sync is OFF by default. Nothing is queued or sent until you run
`enroll` and then `approve`. Run `sync preview --json` first: it prints the
field-set digest of this build and the exact records that would be sent;
`approve --expect` must be given that digest. Records contain task metadata
only (never prompts, source, tool output, secrets, paths, repository, branch,
hostname or OS user). Delivery happens only while the daemon runs.
The credential is read from standard input only and stored in
<state dir>/sync/credential (mode 0600); it is never printed.
--ca-file adds the certificates in <pem> (certificates only; a private key is
refused) as extra trust anchors for this one endpoint, on top of the built-in
roots, stored in <state dir>/sync/ca.pem. You are choosing who may impersonate
your control plane: give only the CA of a server you run. To change it, run
`sync disable --yes` and enrol again; `sync status` shows its fingerprints.

What each command does, and what none of them does:
  pause    stops delivery; keeps the enrolment, the approval and queued records.
  resume   restarts delivery after an operator pause.
  disable  clears the local sync state: enrolment, approval, queue, dead
           letters, the stored credential and any extra CA bundle. It does not revoke the
           credential on the control plane and does not delete data that was
           already synchronized; both are control-plane actions.";

/// Exit status 1: the command ran and could not do what was asked.
const FAILED: i32 = 1;
/// Exit status 2: the arguments were wrong.
const USAGE_ERROR: i32 = 2;

#[derive(Debug)]
struct Fail {
    code: i32,
    message: String,
}

fn usage(message: impl Into<String>) -> Fail {
    Fail {
        code: USAGE_ERROR,
        message: message.into(),
    }
}

fn failed(message: impl Into<String>) -> Fail {
    Fail {
        code: FAILED,
        message: message.into(),
    }
}

/// A ledger error as text. `SyncState` carries only fixed strings; any other
/// error is reported by kind, never with record content.
fn ledger_fail(e: LedgerError) -> Fail {
    match e {
        LedgerError::SyncState(msg) => failed(msg),
        LedgerError::SchemaNotCurrent { .. } => {
            failed("the ledger schema is not current; run the daemon or a writing command once")
        }
        _ => failed("the ledger could not be used"),
    }
}

type Outcome<T> = Result<T, Fail>;

/// Entry point; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    match dispatch(args) {
        Ok(()) => 0,
        Err(f) => {
            eprintln!("libra-governor sync: {}", f.message);
            f.code
        }
    }
}

fn dispatch(args: &[String]) -> Outcome<()> {
    let (cmd, rest) = match args.split_first() {
        None => return Err(usage(USAGE)),
        Some((c, r)) => (c.as_str(), r),
    };
    if matches!(cmd, "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    // `<subcommand> --help` prints help and never reaches a handler.
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    match cmd {
        "enroll" => enroll(rest),
        "approve" => approve(rest),
        "status" => status(rest),
        "preview" => preview(rest),
        "pause" => no_args(rest, "pause").and_then(|()| pause()),
        "resume" => no_args(rest, "resume").and_then(|()| resume()),
        "disable" => disable(rest),
        other => Err(usage(format!("unknown sync command {other}\n\n{USAGE}"))),
    }
}

fn no_args(rest: &[String], name: &str) -> Outcome<()> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(usage(format!("sync {name} takes no arguments")))
    }
}

/// Flags: `valued` take one value, `switches` take none. Unknown flags and
/// positional arguments are errors; a repeated flag is an error.
struct Flags {
    values: Vec<(String, String)>,
    switches: Vec<String>,
}

impl Flags {
    fn parse(args: &[String], valued: &[&str], switches: &[&str]) -> Outcome<Self> {
        let mut out = Self {
            values: Vec::new(),
            switches: Vec::new(),
        };
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let name = a
                .strip_prefix("--")
                .ok_or_else(|| usage("unexpected argument"))?;
            if valued.contains(&name) {
                let v = it
                    .next()
                    .ok_or_else(|| usage(format!("--{name} needs a value")))?;
                if out.values.iter().any(|(k, _)| k == name) {
                    return Err(usage(format!("--{name} given twice")));
                }
                out.values.push((name.to_string(), v.clone()));
            } else if switches.contains(&name) {
                if out.switches.iter().any(|k| k == name) {
                    return Err(usage(format!("--{name} given twice")));
                }
                out.switches.push(name.to_string());
            } else {
                return Err(usage(format!("unknown argument --{name}")));
            }
        }
        Ok(out)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, name: &str) -> bool {
        self.switches.iter().any(|k| k == name)
    }
}

fn ledger_path() -> Outcome<PathBuf> {
    libra_governor_daemon::paths::ledger_path()
        .map_err(|_| failed("the state directory could not be resolved"))
}

/// Open for writing (creates the state directory and the ledger if needed).
fn open_writable() -> Outcome<(LedgerStore, PathBuf)> {
    libra_governor_daemon::paths::ensure_state_dir()
        .map_err(|_| failed("the state directory could not be created"))?;
    let path = ledger_path()?;
    let store = LedgerStore::open(&path).map_err(ledger_fail)?;
    Ok((store, path))
}

/// Open an existing ledger for writing without creating anything: a command that
/// only changes an enrolment has nothing to do on a fresh install.
fn open_existing_writable() -> Outcome<(LedgerStore, PathBuf)> {
    let path = ledger_path()?;
    if !path.exists() {
        return Err(failed(
            "sync is not enrolled; run `libra-governor sync enroll` first",
        ));
    }
    let store = LedgerStore::open(&path).map_err(ledger_fail)?;
    Ok((store, path))
}

/// Open read-only; `None` when no ledger exists yet.
fn open_read_only() -> Outcome<Option<LedgerStore>> {
    let path = ledger_path()?;
    if !path.exists() {
        return Ok(None);
    }
    LedgerStore::open_read_only(&path)
        .map(Some)
        .map_err(ledger_fail)
}

// ---- enroll -----------------------------------------------------------------

/// A 32-byte installation salt made of two v4 UUIDs drawn from the OS CSPRNG
/// (so 244 random bits, not 256: the UUID version and variant bits are fixed).
/// Fresh on every enrolment.
fn fresh_salt() -> [u8; 32] {
    let (first, second) = (Uuid::new_v4().into_bytes(), Uuid::new_v4().into_bytes());
    std::array::from_fn(|i| if i < 16 { first[i] } else { second[i - 16] })
}

/// The installation id must be the canonical lower-case hyphenated UUID text
/// the control plane accepts.
fn parse_installation_id(raw: &str) -> Outcome<Uuid> {
    Uuid::parse_str(raw)
        .ok()
        .filter(|u| u.hyphenated().to_string() == raw)
        .ok_or_else(|| usage("--installation-id must be a lower-case hyphenated UUID"))
}

/// A refused `--ca-file` as text: a fixed reason, never file content.
fn ca_source_fail(problem: libra_governor_daemon::sync_tick::CaSourceProblem) -> Fail {
    use libra_governor_daemon::sync_tick::CaSourceProblem as P;
    match problem {
        P::Unreadable => {
            failed("the --ca-file could not be read (it must be a regular file, not a link)")
        }
        P::NotRegular => failed("the --ca-file is not a regular file"),
        P::Invalid(e) => failed(format!("the --ca-file was refused: {e}")),
    }
}

/// Read the credential from stdin: at most 1 KiB, trimmed, never echoed.
fn read_credential_stdin(mut input: impl Read) -> Outcome<String> {
    let mut text = String::new();
    input
        .by_ref()
        .take(1025)
        .read_to_string(&mut text)
        .map_err(|_| failed("the credential on standard input could not be read"))?;
    if text.len() > 1024 {
        return Err(failed("the credential on standard input is too long"));
    }
    let value = text.trim().to_string();
    if value.is_empty() {
        return Err(failed("no credential was given on standard input"));
    }
    Ok(value)
}

fn enroll(args: &[String]) -> Outcome<()> {
    let flags = Flags::parse(
        args,
        &["endpoint", "installation-id", "ca-file"],
        &[
            "credential-stdin",
            "allow-private-network",
            "confirm-private-network",
        ],
    )?;
    let endpoint = flags
        .value("endpoint")
        .ok_or_else(|| usage("--endpoint <https-url> is required"))?;
    let installation_id = parse_installation_id(
        flags
            .value("installation-id")
            .ok_or_else(|| usage("--installation-id <uuid> is required"))?,
    )?;
    if !flags.has("credential-stdin") {
        return Err(usage(
            "--credential-stdin is required: the credential is read from standard input only",
        ));
    }
    let allow_private = flags.has("allow-private-network");
    if allow_private && !flags.has("confirm-private-network") {
        return Err(usage(
            "--allow-private-network lets this installation send metadata to a private-network \
             address (10/8, 172.16/12, 192.168/16, fc00::/7, 100.64/10). Link-local, loopback \
             and cloud-metadata addresses stay refused. Add --confirm-private-network to \
             confirm that the endpoint is yours",
        ));
    }
    if flags.has("confirm-private-network") && !allow_private {
        return Err(usage(
            "--confirm-private-network only goes with --allow-private-network",
        ));
    }
    if std::io::stdin().is_terminal() {
        return Err(failed(
            "the credential must be piped on standard input, not typed; for example: \
             printf %s \"$TOKEN\" | libra-governor sync enroll ... --credential-stdin",
        ));
    }
    let credential = read_credential_stdin(std::io::stdin())?;
    // Same rules as the daemon and the sync client apply, checked before any
    // ledger state is touched so a bad value leaves nothing behind.
    libra_governor_daemon::sync_tick::validate_credential(&credential).map_err(|_| {
        failed(
            "the credential is not acceptable: it must be visible ASCII without whitespace \
             and at most 512 bytes",
        )
    })?;
    // The CA bundle is read and validated before any state is touched too.
    let ca = flags
        .value("ca-file")
        .map(|p| libra_governor_daemon::sync_tick::read_ca_source(std::path::Path::new(p)))
        .transpose()
        .map_err(ca_source_fail)?;
    let (mut ledger, ledger_path) = open_writable()?;
    ledger
        .sync_enroll(installation_id, fresh_salt(), endpoint, allow_private)
        .map_err(ledger_fail)?;
    let stored = libra_governor_daemon::sync_tick::write_credential(&ledger_path, &credential)
        .is_ok()
        && match &ca {
            Some((bytes, _)) => {
                libra_governor_daemon::sync_tick::write_ca(&ledger_path, bytes).is_ok()
            }
            // No CA this time: a stale bundle must not outlive its enrolment.
            None => libra_governor_daemon::sync_tick::remove_ca(&ledger_path).is_ok(),
        };
    if !stored {
        // Do not leave an enrolment without its files, or files without it.
        let _ = ledger.sync_disable();
        let _ = libra_governor_daemon::sync_tick::remove_credential(&ledger_path);
        let _ = libra_governor_daemon::sync_tick::remove_ca(&ledger_path);
        return Err(failed(
            "the credential or CA bundle could not be stored; nothing was enrolled",
        ));
    }
    if let Some((_, fingerprints)) = &ca {
        println!(
            "extra trust anchors stored ({}): SHA-256 {}",
            fingerprints.len(),
            fingerprints.join(", ")
        );
    }
    println!("sync enrolled (not yet approved): nothing is queued or sent.");
    println!("Next: libra-governor sync preview --json, then sync approve --expect <digest>.");
    Ok(())
}

// ---- approve ----------------------------------------------------------------

/// Strip a trailing `-YYYY-MM` window suffix from a pool id, giving the
/// installation-level pool id that does not change month to month.
fn strip_month_suffix(pool_id: &str) -> &str {
    let bytes = pool_id.as_bytes();
    let n = bytes.len();
    if n >= 8 {
        let tail = &bytes[n - 8..];
        let ok = tail[0] == b'-'
            && tail[1..5].iter().all(u8::is_ascii_digit)
            && tail[5] == b'-'
            && tail[6..8].iter().all(u8::is_ascii_digit);
        if ok {
            return &pool_id[..n - 8];
        }
    }
    pool_id
}

/// The stable local pool id of the monthly shared budget:
/// `metered:local-budget/monthly` (the budget's own pool id,
/// `metered:local-budget/monthly-YYYY-MM`, is month-scoped).
fn stable_pool_id() -> String {
    let month_scoped = format!(
        "{}{}/monthly-0000-00",
        libra_governor_domain::METERED_POOL_PREFIX,
        libra_governor_domain::LOCAL_BUDGET_OWNER
    );
    strip_month_suffix(&month_scoped).to_string()
}

/// Canonical JSON bytes of the approved policy: `<state dir>/shared-budget.json`
/// when it exists, else the fixed marker for "no shared budget configured".
fn canonical_policy(state_dir: &std::path::Path) -> Outcome<Vec<u8>> {
    let path = state_dir.join(libra_governor_daemon::shared_budget_file::SHARED_BUDGET_FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| failed("the shared budget file is not valid JSON"))?;
            Ok(canonical_json(&value))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(canonical_json(&json!({"shared_budget": "not_configured"})))
        }
        Err(_) => Err(failed("the shared budget file could not be read")),
    }
}

fn approve(args: &[String]) -> Outcome<()> {
    let flags = Flags::parse(args, &["expect", "member-alias"], &[])?;
    let expect = flags.value("expect").ok_or_else(|| {
        usage("--expect <field-set-digest> is required (see `sync preview --json`)")
    })?;
    let state_dir = libra_governor_daemon::paths::state_dir()
        .map_err(|_| failed("the state directory could not be resolved"))?;
    let approval = SyncApproval {
        local_pool_id: stable_pool_id(),
        canonical_policy: canonical_policy(&state_dir)?,
        member_alias: flags.value("member-alias").map(str::to_string),
        pricing_version: libra_governor_gateway::pricing::PRICING_VERSION.to_string(),
    };
    let (mut ledger, ledger_path) = open_existing_writable()?;
    ledger
        .sync_approve(expect, &approval)
        .map_err(ledger_fail)?;
    if !libra_governor_daemon::sync_tick::credential_present(&ledger_path) {
        eprintln!(
            "libra-governor sync: warning: no usable credential is stored; delivery will pause \
             until it is restored (run `sync enroll` again after `sync disable --yes`)"
        );
    }
    println!("sync approved: records for tasks closed from now on are queued.");
    println!("Nothing already closed is uploaded. Delivery runs only while the daemon runs.");
    Ok(())
}

// ---- status / preview -------------------------------------------------------

/// `host[:port]` of an enrolled endpoint (never the path or credentials).
fn endpoint_host(endpoint: &str) -> Option<String> {
    let rest = endpoint
        .strip_prefix("https://")
        .or_else(|| endpoint.strip_prefix("http://"))?;
    Some(rest.split('/').next()?.to_string())
}

fn status(args: &[String]) -> Outcome<()> {
    let flags = Flags::parse(args, &[], &["json"])?;
    let as_json = flags.has("json");
    let store = open_read_only()?;
    let (mut doc, extras) = match &store {
        Some(store) => {
            let st = store.sync_state().map_err(ledger_fail)?;
            let extras = json!({
                "endpoint_host": st.endpoint.as_deref().and_then(endpoint_host),
                "allow_private_network": st.allow_private_network,
                "member_alias": st.member_alias,
                "sync_gap_since": st.gap_since,
                "duplicate_acked": st.duplicate_acked_count,
            });
            (crate::sync_view::load(store).map_err(ledger_fail)?, extras)
        }
        None => (
            crate::sync_view::not_enrolled(),
            json!({
                "endpoint_host": null,
                "allow_private_network": false,
                "member_alias": null,
                "sync_gap_since": null,
                "duplicate_acked": 0,
            }),
        ),
    };
    let credential_present = ledger_path()
        .map(|p| libra_governor_daemon::sync_tick::credential_present(&p))
        .unwrap_or(false);
    if let Value::Object(extra) = extras {
        doc.extend(extra);
    }
    doc.insert("credential_present".into(), json!(credential_present));
    if let Ok(p) = ledger_path() {
        crate::sync_view::with_trust(&mut doc, &p);
    }
    doc.insert(
        "delivery_note".into(),
        json!("delivery runs only while the daemon runs; records dropped before delivery are counted in sync_gap and never re-sent"),
    );
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&Value::Object(doc)).unwrap_or_default()
        );
        return Ok(());
    }
    let s = |k: &str| match &doc[k] {
        Value::Null => "-".to_string(),
        Value::String(t) => t.clone(),
        other => other.to_string(),
    };
    println!("sync state:        {}", s("sync_state"));
    println!("pause reason:      {}", s("pause_reason"));
    if !doc["pause_detail"].is_null() {
        println!("pause detail:      {}", s("pause_detail"));
    }
    println!("endpoint host:     {}", s("endpoint_host"));
    println!("private network:   {}", s("allow_private_network"));
    println!("credential stored: {}", s("credential_present"));
    println!("extra CA pinned:   {}", s("ca_pinned"));
    if let Some(fingerprints) = doc["ca_fingerprints"].as_array() {
        for f in fingerprints.iter().filter_map(Value::as_str) {
            println!("  CA SHA-256:      {f}");
        }
    }
    println!("this build digest: {}", s("field_set_digest"));
    println!("approved digest:   {}", s("approved_field_set_digest"));
    println!("queued records:    {}", s("outbox_pending"));
    println!("dead-lettered:     {}", s("dead_lettered"));
    println!(
        "sync gap (unreported losses, unknown coverage): {}",
        s("sync_gap_count")
    );
    println!("last ack:          {}", s("last_ack_at"));
    println!("next retry:        {}", s("next_retry_at"));
    println!("consecutive fails: {}", s("consecutive_failures"));
    println!("note: {}", s("delivery_note"));
    Ok(())
}

/// Names of the fields a record can carry, from the embedded schema (the
/// same schema the digest is computed over).
fn field_names() -> Vec<String> {
    serde_json::from_str::<Value>(sync_record::TASK_RECORD_SCHEMA_JSON)
        .ok()
        .and_then(|v| v.get("properties").and_then(Value::as_object).cloned())
        .map(|props| {
            props
                .keys()
                .filter(|k| *k != "synthetic")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Split queued records into those of this build's schema (what would be
/// sent) and the count of any other (a schema older than this build).
fn split_current_records(records: Vec<Value>) -> (Vec<Value>, u64) {
    let (current, stale): (Vec<Value>, Vec<Value>) = records.into_iter().partition(|r| {
        r.get("schema_version").and_then(Value::as_str) == Some(sync_record::RECORD_SCHEMA_VERSION)
    });
    (current, stale.len() as u64)
}

fn preview(args: &[String]) -> Outcome<()> {
    let flags = Flags::parse(args, &[], &["json"])?;
    if !flags.has("json") {
        return Err(usage("sync preview needs --json"));
    }
    let (state, approved, records, stale, gap) = match open_read_only()? {
        Some(store) => {
            let st = store.sync_state().map_err(ledger_fail)?;
            let (records, stale) = split_current_records(
                store
                    .sync_outbox_payloads(100)
                    .map_err(ledger_fail)?
                    .iter()
                    .filter_map(|p| serde_json::from_str(p).ok())
                    .collect(),
            );
            (
                st.state.as_str().to_string(),
                st.approved_digest.clone(),
                records,
                stale,
                json!({"count": st.gap_count, "since": st.gap_since}),
            )
        }
        None => (
            "not_enrolled".to_string(),
            None,
            Vec::new(),
            0,
            json!({"count": 0, "since": null}),
        ),
    };
    let ca_fingerprints = ledger_path()
        .map(|p| libra_governor_daemon::sync_tick::ca_fingerprints(&p))
        .unwrap_or_default();
    let doc = json!({
        "sync_state": state,
        "field_set_digest": sync_record::field_set_digest(),
        "approved_field_set_digest": approved,
        "ca_pinned": !ca_fingerprints.is_empty(),
        "ca_fingerprints": ca_fingerprints,
        "fields": field_names(),
        // The records exactly as stored (and as they would be sent): the
        // closed task record (schema 0.2), metadata only.
        "records": records,
        // Rows queued under an older schema stay in the queue, are never
        // sent, and are dead-lettered as `schema_changed` when the operator
        // approves this build's digest.
        "stale_records_not_sent": stale,
        "sync_gap": gap,
        "note": "no batch_id or sent_at yet (assigned at send). Records are queued only for tasks closed after approval; nothing already closed is uploaded.",
    });
    println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
    Ok(())
}

// ---- pause / resume / disable -----------------------------------------------

fn pause() -> Outcome<()> {
    let (mut ledger, _) = open_existing_writable()?;
    ledger.sync_pause().map_err(ledger_fail)?;
    println!("sync paused: queued records are kept; tasks closed meanwhile count toward sync_gap.");
    Ok(())
}

fn resume() -> Outcome<()> {
    let (mut ledger, _) = open_existing_writable()?;
    ledger.sync_resume().map_err(ledger_fail)?;
    println!("sync resumed.");
    Ok(())
}

fn disable(args: &[String]) -> Outcome<()> {
    let flags = Flags::parse(args, &[], &["yes"])?;
    if !flags.has("yes") {
        return Err(usage(
            "sync disable clears the queue, the dead letters, the stored credential and any extra CA bundle; add --yes to confirm",
        ));
    }
    let path = ledger_path()?;
    // Credential first (idempotent), then the ledger state: if the credential
    // cannot be removed the enrolment is left as it was and the operator is told.
    if libra_governor_daemon::sync_tick::remove_credential(&path).is_err()
        || libra_governor_daemon::sync_tick::remove_ca(&path).is_err()
    {
        return Err(failed(
            "the stored credential or CA bundle could not be removed (the credential may already \
             be gone) and sync state was left in place; delete <state dir>/sync/credential and \
             <state dir>/sync/ca.pem by hand and run disable again",
        ));
    }
    if !path.exists() {
        println!("sync is not enrolled: nothing to disable.");
        return Ok(());
    }
    let (mut ledger, _) = open_existing_writable()?;
    ledger.sync_disable().map_err(ledger_fail)?;
    println!(
        "sync disabled: the local queue, dead letters, approval, stored credential and any extra CA bundle are cleared.\n\
         This did not revoke the credential on the control plane and did not delete data that \
         was already synchronized; revoke the installation and delete the data there if needed."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn flags_parse_values_and_switches_and_reject_the_rest() {
        let f = Flags::parse(&a(&["--endpoint", "x", "--json"]), &["endpoint"], &["json"]).unwrap();
        assert_eq!(f.value("endpoint"), Some("x"));
        assert!(f.has("json"));
        for bad in [
            a(&["--nope"]),
            a(&["positional"]),
            a(&["--endpoint"]),
            a(&["--endpoint", "a", "--endpoint", "b"]),
            a(&["--json", "--json"]),
        ] {
            assert!(
                Flags::parse(&bad, &["endpoint"], &["json"]).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_month_suffix_is_stripped_to_the_stable_pool_id() {
        assert_eq!(
            strip_month_suffix("metered:local-budget/monthly-2026-12"),
            "metered:local-budget/monthly"
        );
        assert_eq!(stable_pool_id(), "metered:local-budget/monthly");
        // Not a month suffix: left alone.
        assert_eq!(strip_month_suffix("metered:x/y"), "metered:x/y");
        assert_eq!(strip_month_suffix("a-20x6-12"), "a-20x6-12");
        assert_eq!(strip_month_suffix(""), "");
    }

    #[test]
    fn installation_ids_must_be_canonical() {
        let ok = "5b1c2d3e-4f50-4a61-8b72-93a4b5c6d7e8";
        assert!(parse_installation_id(ok).is_ok());
        for bad in [
            "",
            "not-a-uuid",
            "5B1C2D3E-4F50-4A61-8B72-93A4B5C6D7E8",
            "5b1c2d3e4f504a618b7293a4b5c6d7e8",
            "{5b1c2d3e-4f50-4a61-8b72-93a4b5c6d7e8}",
        ] {
            assert!(parse_installation_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_stdin_credential_is_trimmed_bounded_and_never_empty() {
        assert_eq!(
            read_credential_stdin("tok-1\n".as_bytes()).unwrap(),
            "tok-1"
        );
        assert!(read_credential_stdin("".as_bytes()).is_err());
        assert!(read_credential_stdin("  \n".as_bytes()).is_err());
        assert!(read_credential_stdin("x".repeat(1024).as_bytes()).is_ok());
        assert!(read_credential_stdin("x".repeat(1025).as_bytes()).is_err());
        let err = read_credential_stdin("x".repeat(2000).as_bytes())
            .err()
            .unwrap();
        assert!(!err.message.contains("xxxx"));
    }

    #[test]
    fn salts_are_fresh_each_time() {
        assert_ne!(fresh_salt(), fresh_salt());
        assert_ne!(fresh_salt(), [0u8; 32]);
    }

    #[test]
    fn the_endpoint_host_never_includes_the_path() {
        assert_eq!(
            endpoint_host("https://sync.example.test:8443/cp/v1"),
            Some("sync.example.test:8443".into())
        );
        assert_eq!(endpoint_host("ftp://x"), None);
    }

    #[test]
    fn the_field_names_come_from_the_schema_without_the_fixture_marker() {
        let names = field_names();
        assert!(names.contains(&"task_id".to_string()));
        assert!(names.contains(&"gj3".to_string()));
        assert!(!names.contains(&"synthetic".to_string()));
        for forbidden in ["prompt", "path", "repository", "branch", "hostname"] {
            assert!(!names.iter().any(|n| n == forbidden), "{forbidden}");
        }
    }

    #[test]
    fn the_policy_is_the_canonical_json_of_the_shared_budget_file_or_a_fixed_marker() {
        let dir = tempfile::tempdir().unwrap();
        let none = canonical_policy(dir.path()).unwrap();
        assert_eq!(none, br#"{"shared_budget":"not_configured"}"#.to_vec());
        std::fs::write(
            dir.path().join("shared-budget.json"),
            br#"{ "b": 1, "a": [2, 3] }"#,
        )
        .unwrap();
        assert_eq!(
            canonical_policy(dir.path()).unwrap(),
            br#"{"a":[2,3],"b":1}"#.to_vec()
        );
        std::fs::write(dir.path().join("shared-budget.json"), b"{not json").unwrap();
        assert!(canonical_policy(dir.path()).is_err());
    }

    #[test]
    fn private_network_needs_an_explicit_confirmation_and_nothing_is_read() {
        // Both refusals happen before stdin is read or any state is touched.
        let base = [
            "--endpoint",
            "https://sync.example.test",
            "--installation-id",
            "5b1c2d3e-4f50-4a61-8b72-93a4b5c6d7e8",
            "--credential-stdin",
        ];
        let mut unconfirmed = a(&base);
        unconfirmed.push("--allow-private-network".into());
        assert_eq!(enroll(&unconfirmed).err().unwrap().code, USAGE_ERROR);
        let mut orphan = a(&base);
        orphan.push("--confirm-private-network".into());
        assert_eq!(enroll(&orphan).err().unwrap().code, USAGE_ERROR);
        // Missing pieces are usage errors too.
        assert_eq!(
            enroll(&a(&["--endpoint", "https://x.test"]))
                .err()
                .unwrap()
                .code,
            USAGE_ERROR
        );
        assert_eq!(
            dispatch(&a(&["frobnicate"])).err().unwrap().code,
            USAGE_ERROR
        );
        assert_eq!(dispatch(&a(&["disable"])).err().unwrap().code, USAGE_ERROR);
        assert_eq!(dispatch(&a(&["preview"])).err().unwrap().code, USAGE_ERROR);
        assert_eq!(dispatch(&a(&["approve"])).err().unwrap().code, USAGE_ERROR);
    }

    #[test]
    fn preview_lists_only_records_of_this_builds_schema() {
        let current = json!({"schema_version": sync_record::RECORD_SCHEMA_VERSION, "n": 1});
        let old = json!({"schema_version": "libra.sync.task-record/0.1", "n": 2});
        let none = json!({"n": 3});
        let (records, stale) = split_current_records(vec![old, current.clone(), none]);
        assert_eq!(records, vec![current]);
        assert_eq!(stale, 2);
    }

    #[test]
    fn the_fields_a_preview_lists_include_the_0_2_blocks() {
        let names = field_names();
        assert!(names.iter().any(|n| n == "replan"));
        assert!(names.iter().any(|n| n == "admission"));
        assert!(!names.iter().any(|n| n == "synthetic"));
    }
}
