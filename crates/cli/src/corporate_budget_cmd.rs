//! `libra-governor corporate-budget <register|approve|list|show|enable|disable|test|verify|rotate-installation-id>`
//! (HORO-2570, `docs/corporate-budget/contract.md`) — the operator flow for
//! the enterprise budget authority connector.
//!
//! Registrations live in `<state_dir>/corporate-budget/registrations/`.
//! `approve` measures the connector's identity itself and never takes a
//! digest from a flag; nothing here ever sends `reserve`, `settle`,
//! `release` or `charge`. Failures print one line,
//! `corporate-budget: error: <code>: <detail>`, on stderr; connector-controlled
//! text is stripped of control characters and bounded before it is shown.
//! Exit codes: 0 ok, 1 failure, 2 usage, 3 confirmation required.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use corporate_budget::binding::BindingError;
use corporate_budget::client::{CallError, Client};
use corporate_budget::identity::{self, MeasuredIdentity};
use corporate_budget::registration::{
    check_uniqueness, load_registration_file, load_registrations, Registration,
};
use corporate_budget::wire::{DescribeResult, Frame};
use libra_governor_daemon::enterprise_budget::{
    rotate_installation_id, RotateError, HOME_DIR_NAME,
};
use libra_governor_daemon::shared_budget::SharedBudgetRuntime;
use libra_governor_daemon::shared_budget_file::LoadedSharedBudget;
use libra_governor_daemon::write_lock::{acquire_private, WriteLockGuard};
use libra_governor_ledger::LedgerStore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const HELP: &str = "Usage:\n  \
    libra-governor corporate-budget register --registration-id <id> --connector-id <id> --connector-version <v> --executable <abs-path> [--arg <a>]... [--runtime-file <abs-path>]... --authority-id <id> --pool-fingerprint <f> --pool-alias <a> --amount-basis <basis> --endpoint-owner <text> --consented-by <text> --consent-reference <text> [--max-staleness-secs <n>] [--lease-secs <n>] [--timeout-ms <n>]\n  \
    libra-governor corporate-budget approve <registration-id> [--yes --expect <fingerprint>]\n  \
    libra-governor corporate-budget list [--json]\n  \
    libra-governor corporate-budget show <registration-id> [--json]\n  \
    libra-governor corporate-budget enable <registration-id>\n  \
    libra-governor corporate-budget disable <registration-id>\n  \
    libra-governor corporate-budget test <registration-id> [--json]\n  \
    libra-governor corporate-budget verify <registration-id> [--json]\n  \
    libra-governor corporate-budget rotate-installation-id\n\n\
    approve measures the connector, runs one describe, prints what it would bind and writes \
    the approval only with --yes and the fingerprint the preview printed. enable and disable clear the approval (the manifest digest \
    covers `enabled`), so run approve again after enable. approve, verify and test refuse a connector that is not owned by root or you, or that is \
    group- or world-writable (or under such a directory). verify re-measures the approved identity \
    and sends one describe (contract s2), nothing else. test sends one describe and one \
    balance. None of them ever sends a reserve.";

const DISPLAY_CHARS: usize = 64;
const ERROR_CHARS: usize = 240;
const DEFAULT_MAX_STALENESS_SECS: u64 = 300;
const DEFAULT_LEASE_SECS: u64 = 7_200;
const DEFAULT_TIMEOUT_MS: u64 = 1_500;

struct Fail {
    code: &'static str,
    detail: String,
    exit: i32,
}

type Outcome<T> = Result<T, Fail>;

fn fail(code: &'static str, detail: impl Into<String>) -> Fail {
    Fail {
        code,
        detail: detail.into(),
        exit: 1,
    }
}

fn usage(detail: impl Into<String>) -> Fail {
    Fail {
        code: "usage",
        detail: detail.into(),
        exit: 2,
    }
}

/// Drops control characters and ANSI CSI sequences, then cuts to `limit`
/// characters, so connector-controlled text cannot rewrite the terminal or
/// break the one-line failure format.
fn sanitize(text: &str, limit: usize) -> String {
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
    out.chars().take(limit).collect()
}

fn clean(text: &str) -> String {
    sanitize(text, DISPLAY_CHARS)
}

struct Opts {
    values: HashMap<String, Vec<String>>,
    switches: HashSet<String>,
    positional: Vec<String>,
}

impl Opts {
    fn parse(args: &[String], value_flags: &[&str], switch_flags: &[&str]) -> Outcome<Opts> {
        let mut opts = Opts {
            values: HashMap::new(),
            switches: HashSet::new(),
            positional: Vec::new(),
        };
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let Some(name) = arg.strip_prefix("--") else {
                opts.positional.push(arg.clone());
                continue;
            };
            if switch_flags.contains(&name) {
                opts.switches.insert(name.to_owned());
            } else if value_flags.contains(&name) {
                // The value is taken verbatim, so `--arg --config` works.
                let value = iter
                    .next()
                    .ok_or_else(|| usage(format!("--{name} needs a value")))?;
                opts.values
                    .entry(name.to_owned())
                    .or_default()
                    .push(value.clone());
            } else {
                return Err(usage(format!("unknown option --{}", sanitize(name, 40))));
            }
        }
        Ok(opts)
    }

    fn one(&self, name: &str) -> Outcome<&str> {
        match self.values.get(name).map(Vec::as_slice) {
            Some([value]) => Ok(value),
            Some(_) => Err(usage(format!("--{name} given more than once"))),
            None => Err(usage(format!("--{name} is required"))),
        }
    }

    fn many(&self, name: &str) -> &[String] {
        self.values.get(name).map_or(&[], Vec::as_slice)
    }

    fn number(&self, name: &str, default: u64) -> Outcome<u64> {
        match self.values.get(name) {
            None => Ok(default),
            Some(_) => self
                .one(name)?
                .parse()
                .map_err(|_| usage(format!("--{name} must be a whole number"))),
        }
    }

    fn id(&self) -> Outcome<&str> {
        match self.positional.as_slice() {
            [id] => Ok(id),
            _ => Err(usage("exactly one <registration-id> is required")),
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let Some(operation) = args.first().map(String::as_str) else {
        println!("{HELP}");
        return 0;
    };
    if matches!(operation, "--help" | "-h" | "help") {
        println!("{HELP}");
        return 0;
    }
    let rest = &args[1..];
    let result = match operation {
        "register" => register(rest),
        "approve" => approve(rest),
        "list" => list(rest),
        "show" => show(rest),
        "enable" => set_enabled(rest, true),
        "disable" => set_enabled(rest, false),
        "test" => probe(rest),
        "verify" => verify(rest),
        "rotate-installation-id" => rotate(rest),
        other => Err(usage(format!("unknown operation {}", sanitize(other, 40)))),
    };
    match result {
        Ok(()) => 0,
        Err(f) => {
            eprintln!(
                "corporate-budget: error: {}: {}",
                f.code,
                sanitize(&f.detail, ERROR_CHARS)
            );
            f.exit
        }
    }
}

// --- storage ---------------------------------------------------------

fn state_dir() -> Outcome<PathBuf> {
    libra_governor_daemon::paths::state_dir().map_err(|e| fail("no_state_directory", e.to_string()))
}

/// The registration store is operator-trusted state: a symlink in its place
/// could redirect reads and writes elsewhere.
fn refuse_symlink_dir(path: &Path) -> Outcome<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(fail("path_is_symlink", path.display().to_string()))
        }
        Ok(m) if !m.is_dir() => Err(fail("path_not_directory", path.display().to_string())),
        _ => Ok(()),
    }
}

fn home() -> Outcome<PathBuf> {
    let home = state_dir()?.join(HOME_DIR_NAME);
    refuse_symlink_dir(&home)?;
    Ok(home)
}

fn registrations_dir(home: &Path) -> Outcome<PathBuf> {
    let dir = home.join("registrations");
    refuse_symlink_dir(&dir)?;
    Ok(dir)
}

/// Serializes every read-modify-write of the registration store across CLI
/// processes (the lock is the daemon's private write lock on a sidecar of
/// `<home>/registrations`, bounded wait).
fn lock_registrations(home: &Path) -> Outcome<WriteLockGuard> {
    create_private_dir(home).map_err(|e| fail("registration_unwritable", e.to_string()))?;
    refuse_symlink_dir(home)?;
    acquire_private(&home.join("registrations"))
        .map_err(|e| fail("lock_unavailable", e.to_string()))
}

fn registration_path(home: &Path, id: &str) -> Outcome<PathBuf> {
    let safe = !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !safe {
        return Err(usage(
            "registration id must be 1..=128 of [A-Za-z0-9._-] and not start with '.'",
        ));
    }
    Ok(registrations_dir(home)?.join(format!("{id}.json")))
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn staging_path(path: &Path) -> PathBuf {
    path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()))
}

/// Writes a new `0600` file at `path`, refusing to overwrite: the content
/// is staged and then hard-linked into place.
fn publish_new(path: &Path, text: &str) -> std::io::Result<()> {
    let staged = staging_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let linked = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::hard_link(&staged, path));
    let _ = fs::remove_file(&staged);
    linked
}

/// Atomically replaces `path` with a new `0600` file.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let staged = staging_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&staged, path));
    if written.is_err() {
        let _ = fs::remove_file(&staged);
    }
    written
}

fn render(registration: &Registration) -> String {
    let mut text = serde_json::to_string_pretty(registration).expect("Registration serializes");
    text.push('\n');
    text
}

fn load_one(home: &Path, id: &str) -> Outcome<(PathBuf, Registration)> {
    let path = registration_path(home, id)?;
    if !path.exists() {
        return Err(fail("registration_missing", id));
    }
    let registration = load_registration_file(&path)
        .map_err(|e| fail("registration_unreadable", e.to_string()))?;
    if registration.registration_id.as_str() != id {
        return Err(fail(
            "registration_id_mismatch",
            "the file name and registration_id differ",
        ));
    }
    Ok((path, registration))
}

/// Every registration on disk, failing on any unreadable file: one that
/// could not be read might hide a second enabled binding for the pool.
fn load_all(home: &Path) -> Outcome<Vec<Registration>> {
    let dir = registrations_dir(home)?;
    if !dir.exists() {
        return Ok(Vec::new());
    }
    load_registrations(&dir).map_err(|e| fail("registrations_unreadable", e.to_string()))
}

fn installation_id(home: &Path, create: bool) -> Outcome<String> {
    let path = home.join("installation_id");
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(fail("path_is_symlink", path.display().to_string()));
    }
    let read = || {
        fs::read_to_string(&path)
            .map(|t| t.trim().to_owned())
            .map_err(|e| (e.kind() == std::io::ErrorKind::NotFound, e.to_string()))
    };
    let id = match read() {
        Ok(id) => id,
        Err((true, _)) if create => {
            create_private_dir(home).map_err(|e| fail("identity_unwritable", e.to_string()))?;
            match publish_new(&path, &uuid::Uuid::new_v4().to_string()) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(fail("identity_unwritable", e.to_string())),
            }
            read().map_err(|(_, e)| fail("identity_unreadable", e))?
        }
        Err((true, _)) => {
            return Err(fail(
                "installation_unregistered",
                "run `libra-governor corporate-budget register` first",
            ))
        }
        Err((false, e)) => return Err(fail("identity_unreadable", e)),
    };
    if uuid::Uuid::parse_str(&id).is_err() {
        return Err(fail("installation_id_invalid", "not a UUID"));
    }
    Ok(id)
}

fn state_label(registration: &Registration) -> &'static str {
    if !registration.enabled {
        "disabled"
    } else if !registration.approval.approved {
        "unapproved"
    } else {
        "approved"
    }
}

fn pool_label(registration: &Registration) -> String {
    let pool = &registration.binding.pool;
    format!(
        "{}/{}",
        pool.account_fingerprint.as_str(),
        pool.pool_alias.as_str()
    )
}

// --- register --------------------------------------------------------

fn register(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(
        args,
        &[
            "registration-id",
            "connector-id",
            "connector-version",
            "executable",
            "arg",
            "runtime-file",
            "authority-id",
            "pool-fingerprint",
            "pool-alias",
            "amount-basis",
            "max-staleness-secs",
            "lease-secs",
            "timeout-ms",
            "endpoint-owner",
            "consented-by",
            "consent-reference",
        ],
        &[],
    )?;
    if !opts.positional.is_empty() {
        return Err(usage("register takes only options"));
    }
    let id = opts.one("registration-id")?;
    let runtime_files: Vec<Value> = opts
        .many("runtime-file")
        .iter()
        .map(|path| json!({"path": path, "sha256": ""}))
        .collect();
    let registration: Registration = serde_json::from_value(json!({
        "capability": "corporate_budget_authority",
        "contract_version": "libra.corporate-budget/0.1",
        "registration_id": id,
        "connector_id": opts.one("connector-id")?,
        "connector_version": opts.one("connector-version")?,
        "enabled": true,
        "transport": {
            "kind": "oneshot_stdio",
            "executable": opts.one("executable")?,
            "args": opts.many("arg"),
            "environment": {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
        },
        "timeout_ms": opts.number("timeout-ms", DEFAULT_TIMEOUT_MS)?,
        "binding": {
            "authority_id": opts.one("authority-id")?,
            "pool": {
                "account_fingerprint": opts.one("pool-fingerprint")?,
                "pool_alias": opts.one("pool-alias")?
            },
            "unit": "usd_cents",
            "amount_basis": opts.one("amount-basis")?,
            "max_staleness_secs": opts.number("max-staleness-secs", DEFAULT_MAX_STALENESS_SECS)?,
            "lease_secs": opts.number("lease-secs", DEFAULT_LEASE_SECS)?
        },
        "trust_mode": "budget_authority",
        "approval": {
            "approved": false,
            "revision": "1",
            "executable_sha256": "",
            "manifest_sha256": "",
            "launch_tuple_sha256": "",
            "runtime_files": runtime_files,
            "endpoint_owner": opts.one("endpoint-owner")?,
            "consent": {
                "consented_by": opts.one("consented-by")?,
                "recorded_at_reference": opts.one("consent-reference")?
            }
        }
    }))
    .map_err(|e| fail("invalid_registration", e.to_string()))?;
    registration
        .validate()
        .map_err(|e| fail("invalid_registration", e.to_string()))?;

    let home = home()?;
    let path = registration_path(&home, id)?;
    let _lock = lock_registrations(&home)?;
    if path.exists() {
        return Err(fail("registration_exists", id));
    }
    let mut all = load_all(&home)?;
    all.push(registration.clone());
    check_uniqueness(&all).map_err(|e| fail("registration_conflict", e.to_string()))?;

    installation_id(&home, true)?;
    create_private_dir(&registrations_dir(&home)?)
        .map_err(|e| fail("registration_unwritable", e.to_string()))?;
    match publish_new(&path, &render(&registration)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(fail("registration_exists", id));
        }
        Err(e) => return Err(fail("registration_unwritable", e.to_string())),
    }
    println!(
        "registered {id} (unapproved); next: libra-governor corporate-budget approve {id} \
         (preview), then approve {id} --yes --expect <fingerprint>"
    );
    Ok(())
}

// --- approve ---------------------------------------------------------

fn describe_failure(error: &CallError) -> Fail {
    let gate = matches!(
        error,
        CallError::Binding(BindingError::MissingCapability(_) | BindingError::BasisNotAccepted)
    );
    fail(
        if gate {
            "capability_gate_failed"
        } else {
            "describe_failed"
        },
        error.to_string(),
    )
}

fn approve(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &["expect"], &["yes"])?;
    let id = opts.id()?;
    let yes = opts.switches.contains("yes");
    let home = home()?;
    let (path, registration) = load_one(&home, id)?;
    if !registration.enabled {
        return Err(fail(
            "registration_disabled",
            format!("run `libra-governor corporate-budget enable {id}` first"),
        ));
    }
    if let Some(why) = untrusted(&registration) {
        return Err(fail("executable_untrusted", why));
    }

    // The CLI measures; no digest ever arrives from a flag.
    let measured = identity::measure_identity(&registration)
        .map_err(|e| fail("measurement_failed", e.to_string()))?;
    let candidate = identity::approve(registration.clone(), measured.clone())
        .map_err(|e| fail("measurement_failed", e.to_string()))?;
    let installation = installation_id(&home, false)?;
    let described = Client::new(candidate.clone(), installation)
        .describe()
        .map_err(|e| describe_failure(&e))?;
    // Everything the preview shows is bound: what a fresh describe says now
    // must match what the operator saw, or `--yes` is refused.
    let fingerprint = measurement_fingerprint(id, &measured, &candidate, &described);
    if yes {
        match opts.values.get("expect").map(Vec::as_slice) {
            Some([expected]) if *expected == fingerprint => {}
            Some([_]) => {
                return Err(fail(
                    "identity_changed_since_preview",
                    "what is being approved differs from the preview; run approve again without --yes",
                ));
            }
            _ => return Err(confirmation_required(&fingerprint)),
        }
    }

    println!("approving registration {id}");
    println!(
        "  connector:     {} {}",
        clean(candidate.connector_id.as_str()),
        clean(candidate.connector_version.as_str())
    );
    println!(
        "  executable:    {}",
        path_display(&candidate.transport.executable)
    );
    println!("  argv:          {:?}", candidate.transport.args);
    println!("  executable sha256:   {}", measured.executable_sha256);
    println!("  manifest sha256:     {}", measured.manifest_sha256);
    println!("  launch tuple sha256: {}", measured.launch_tuple_sha256);
    for (file, digest) in &measured.runtime_file_digests {
        println!("  runtime file:  {} sha256 {digest}", path_display(file));
    }
    println!("  measurement fingerprint: {fingerprint}");
    println!(
        "  binding:       authority {} pool {} basis {} unit usd_cents",
        clean(candidate.binding.authority_id.as_str()),
        clean(&pool_label(&candidate)),
        clean(candidate.binding.amount_basis.as_str()),
    );
    let capabilities = &described.result.capabilities;
    println!(
        "  capability gate: PASS (reserve={} settle={} release={} charge={} get={})",
        capabilities.reserve,
        capabilities.settle,
        capabilities.release,
        capabilities.charge,
        capabilities.get
    );
    let bases: Vec<String> = described
        .result
        .accepted_bases
        .iter()
        .map(|b| clean(b.as_str()))
        .collect();
    println!("  accepted bases: {}", bases.join(", "));
    println!("  max hold:       {}", described.result.max_hold.as_str());
    println!(
        "  authority scope: {:?} {} ({})",
        described.envelope.scope.kind,
        clean(described.envelope.scope.id.as_str()),
        clean(&described.envelope.scope.display)
    );

    if !yes {
        return Err(confirmation_required(&fingerprint));
    }
    let _lock = lock_registrations(&home)?;
    ensure_unchanged(&path, &registration, &measured)?;
    replace(&path, &render(&candidate))
        .map_err(|e| fail("registration_unwritable", e.to_string()))?;
    println!("approved {id}");
    Ok(())
}

fn confirmation_required(fingerprint: &str) -> Fail {
    Fail {
        code: "confirmation_required",
        detail: format!(
            "nothing written; to approve exactly this measurement re-run with --yes --expect {fingerprint}"
        ),
        exit: 3,
    }
}

/// Identifies everything an approval preview shows and binds (registration
/// id, the three approval digests, runtime-file digests, endpoint owner and
/// consent, and the stable fields of the connector's describe answer: scope,
/// authority, capabilities, accepted bases and max hold; never balances or
/// timestamps), so `--yes` can be bound to exactly that.
fn measurement_fingerprint(
    id: &str,
    measured: &MeasuredIdentity,
    candidate: &Registration,
    described: &Frame<DescribeResult>,
) -> String {
    let mut hasher = Sha256::new();
    // Length-prefixed, so no two different field lists hash alike.
    let mut put = |text: &str| {
        hasher.update(text.len().to_string().as_bytes());
        hasher.update(b":");
        hasher.update(text.as_bytes());
        hasher.update(b"\n");
    };
    put(id);
    put(&measured.executable_sha256);
    put(&measured.manifest_sha256);
    put(&measured.launch_tuple_sha256);
    for (path, digest) in &measured.runtime_file_digests {
        put(path);
        put(digest);
    }
    let approval = &candidate.approval;
    put(&approval.endpoint_owner);
    put(&approval.consent.consented_by);
    put(&approval.consent.recorded_at_reference);
    let envelope = &described.envelope;
    put(envelope.authority_id.as_str());
    put(&format!("{:?}", envelope.scope.kind));
    put(envelope.scope.id.as_str());
    put(&envelope.scope.display);
    let capabilities = &described.result.capabilities;
    put(&format!(
        "{} {} {} {} {}",
        capabilities.reserve,
        capabilities.settle,
        capabilities.release,
        capabilities.charge,
        capabilities.get
    ));
    for basis in &described.result.accepted_bases {
        put(basis.as_str());
    }
    put(described.result.max_hold.as_str());
    let bytes: [u8; 32] = hasher.finalize().into();
    bytes[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// The full path (not cut at the display limit), with the canonical path
/// when it differs, since a symlink anywhere in it changes what runs.
fn path_display(path: &str) -> String {
    let shown = sanitize(path, 4_096);
    match fs::canonicalize(path) {
        Ok(canonical) if canonical != Path::new(path) => format!(
            "{shown} (canonical: {}; a symlink is involved)",
            sanitize(&canonical.to_string_lossy(), 4_096)
        ),
        _ => shown,
    }
}

/// Owner, group and mode of one file or directory.
struct Facts {
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Facts {
    fn of(metadata: &fs::Metadata) -> Self {
        Facts {
            uid: metadata.uid(),
            gid: metadata.gid(),
            mode: metadata.mode(),
        }
    }
}

/// Root-only groups: gid 0, and macOS `admin` (80), whose members can
/// already administer the machine.
fn trusted_gid(gid: u32) -> bool {
    gid == 0 || (cfg!(target_os = "macos") && gid == 80)
}

/// Why something on the connector's path cannot be trusted, in a fixed
/// vocabulary. `me` is the current uid. A sticky world-writable directory
/// (`/tmp`) is accepted because other users cannot replace our entries in it.
fn judge(facts: &Facts, is_dir: bool, me: u32) -> Option<&'static str> {
    let world_writable = facts.mode & 0o002 != 0;
    if facts.uid != 0 && facts.uid != me {
        return Some("not_owned_by_trusted_user");
    }
    if !is_dir && facts.mode & 0o6000 != 0 {
        return Some("setuid_or_setgid");
    }
    if is_dir && world_writable && facts.mode & 0o1000 != 0 {
        return None;
    }
    if world_writable {
        return Some("world_writable");
    }
    if facts.mode & 0o020 != 0 && !trusted_gid(facts.gid) {
        return Some("group_writable");
    }
    None
}

/// `<why>: <what>` for the first reason `path` must not be run as a budget
/// connector: not a regular file, or the file or any directory above it
/// (resolved through symlinks, both the link's own directory and the
/// target's) fails [`judge`]. An unreadable path is left to measurement.
fn untrusted_file(label: &str, path: &str) -> Option<String> {
    let me = rustix::process::geteuid().as_raw();
    let shown = sanitize(path, 4_096);
    let target = fs::metadata(path).ok()?;
    if !target.is_file() {
        return Some(format!("not_regular_file: {label} {shown}"));
    }
    if let Some(why) = judge(&Facts::of(&target), false, me) {
        return Some(format!("{why}: {label} {shown}"));
    }
    let canonical = fs::canonicalize(path).ok()?;
    let mut dirs: Vec<PathBuf> = canonical
        .ancestors()
        .skip(1)
        .map(Path::to_path_buf)
        .collect();
    if let Some(parent) = Path::new(path)
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
    {
        dirs.extend(parent.ancestors().map(Path::to_path_buf));
    }
    // Every directory the OS visits resolving the path as written, hop by hop:
    // the one that holds each symlink passed through is above neither
    // canonical path, yet whoever can write there can repoint the link
    // between the digest and the exec.
    match directories_on_path(Path::new(path)) {
        Ok(visited) => dirs.extend(visited),
        Err(()) => return Some(format!("too_many_symlinks: {label} {shown}")),
    }
    dirs.into_iter().find_map(|dir| {
        let why = judge(&Facts::of(&fs::metadata(&dir).ok()?), true, me)?;
        Some(format!(
            "{why}: directory {} of {label} {shown}",
            sanitize(&dir.to_string_lossy(), 4_096)
        ))
    })
}

/// Symlinks one path may pass through before it is refused (the kernel's own
/// limit is 40 on Linux, 32 on macOS).
const MAX_SYMLINK_HOPS: usize = 40;

/// The directories visited resolving an absolute `path` one component at a
/// time: each directory that contains a component, including the directory
/// that holds every symlink passed through and every directory a link leads
/// into, however many hops. `Err(())` when the hop limit is exceeded. An
/// unreadable component ends the walk (measurement reports it).
fn directories_on_path(path: &Path) -> Result<Vec<PathBuf>, ()> {
    fn push_reversed(stack: &mut Vec<std::ffi::OsString>, path: &Path) {
        for component in path.components().rev() {
            stack.push(component.as_os_str().to_os_string());
        }
    }
    let mut visited: Vec<PathBuf> = Vec::new();
    let mut current = PathBuf::from("/");
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    push_reversed(&mut pending, path);
    let mut hops = 0usize;
    while let Some(name) = pending.pop() {
        if name == "/" {
            current = PathBuf::from("/");
            continue;
        }
        if name == "." {
            continue;
        }
        if name == ".." {
            current.pop();
            continue;
        }
        visited.push(current.clone());
        let next = current.join(&name);
        match fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(());
                }
                let Ok(target) = fs::read_link(&next) else {
                    return Ok(visited);
                };
                push_reversed(&mut pending, &target);
            }
            Ok(_) => current = next,
            Err(_) => return Ok(visited),
        }
    }
    Ok(visited)
}

fn untrusted(registration: &Registration) -> Option<String> {
    untrusted_file("executable", &registration.transport.executable).or_else(|| {
        registration
            .approval
            .runtime_files
            .iter()
            .find_map(|file| untrusted_file("runtime file", &file.path))
    })
}

/// The operator confirmed what was displayed: refuse if the connector files
/// or the registration moved since it was measured.
fn ensure_unchanged(
    path: &Path,
    registration: &Registration,
    shown: &MeasuredIdentity,
) -> Outcome<()> {
    let now = identity::measure_identity(registration)
        .map_err(|e| fail("measurement_failed", e.to_string()))?;
    if &now != shown {
        return Err(fail(
            "identity_changed_during_approval",
            "the connector changed after it was measured; nothing written",
        ));
    }
    let on_disk =
        load_registration_file(path).map_err(|e| fail("registration_unreadable", e.to_string()))?;
    if &on_disk != registration {
        return Err(fail(
            "registration_changed_during_approval",
            "the registration file changed; nothing written",
        ));
    }
    Ok(())
}

// --- list / show -----------------------------------------------------

fn list(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &["json"])?;
    if !opts.positional.is_empty() {
        return Err(usage("list takes no arguments"));
    }
    let dir = registrations_dir(&home()?)?;
    let mut paths: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(fail("registrations_unreadable", e.to_string())),
    };
    paths.sort();
    let mut entries = Vec::new();
    let mut invalid = Vec::new();
    for path in &paths {
        let name = path
            .file_name()
            .map(|n| sanitize(&n.to_string_lossy(), 128))
            .unwrap_or_default();
        match load_registration_file(path) {
            Ok(r) => entries.push(json!({
                "registration_id": r.registration_id.as_str(),
                "connector_id": r.connector_id.as_str(),
                "connector_version": r.connector_version.as_str(),
                "authority_id": r.binding.authority_id.as_str(),
                "pool": pool_label(&r),
                "enabled": r.enabled,
                "approved": r.approval.approved,
                "state": state_label(&r),
            })),
            Err(e) => {
                invalid.push(json!({"file": name, "error": sanitize(&e.to_string(), ERROR_CHARS)}))
            }
        }
    }
    if opts.switches.contains("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"registrations": entries, "invalid": invalid}))
                .expect("json serializes")
        );
    } else {
        for e in &entries {
            println!(
                "{}\t{}\t{}\t{}",
                e["registration_id"].as_str().unwrap_or_default(),
                e["state"].as_str().unwrap_or_default(),
                e["pool"].as_str().unwrap_or_default(),
                e["connector_id"].as_str().unwrap_or_default()
            );
        }
        for e in &invalid {
            println!(
                "{}\tinvalid\t{}",
                e["file"].as_str().unwrap_or_default(),
                e["error"].as_str().unwrap_or_default()
            );
        }
    }
    if invalid.is_empty() {
        Ok(())
    } else {
        Err(fail(
            "registration_invalid",
            format!("{} unreadable file(s)", invalid.len()),
        ))
    }
}

fn show(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &["json"])?;
    let id = opts.id()?;
    let (_, registration) = load_one(&home()?, id)?;
    let identity_check = if registration.enabled && registration.approval.approved {
        match identity::verify_identity(&registration) {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("drift: {e}"),
        }
    } else {
        "not_checked".to_owned()
    };
    let trust_check =
        untrusted(&registration).map_or_else(|| "ok".to_owned(), |why| format!("untrusted: {why}"));
    let state = state_label(&registration);
    if opts.switches.contains("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "registration": registration,
                "state": state,
                "identity_check": sanitize(&identity_check, ERROR_CHARS),
                "trust_check": sanitize(&trust_check, ERROR_CHARS),
            }))
            .expect("json serializes")
        );
    } else {
        println!("registration {id}: {state}");
        println!(
            "  connector:  {} {}",
            clean(registration.connector_id.as_str()),
            clean(registration.connector_version.as_str())
        );
        println!(
            "  executable: {}",
            path_display(&registration.transport.executable)
        );
        println!("  trust:      {}", sanitize(&trust_check, ERROR_CHARS));
        println!("  pool:       {}", clean(&pool_label(&registration)));
        println!(
            "  authority:  {}",
            clean(registration.binding.authority_id.as_str())
        );
        println!("  identity:   {}", sanitize(&identity_check, ERROR_CHARS));
    }
    Ok(())
}

// --- enable / disable ------------------------------------------------

/// `enabled` is inside the manifest digest, so flipping it invalidates the
/// approval; clearing it makes that explicit instead of leaving digests
/// that can never verify.
fn set_enabled(args: &[String], enabled: bool) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &[])?;
    let id = opts.id()?;
    let home = home()?;
    let _lock = lock_registrations(&home)?;
    let (path, mut registration) = load_one(&home, id)?;
    if registration.enabled == enabled {
        println!(
            "{id} is already {}",
            if enabled { "enabled" } else { "disabled" }
        );
        return Ok(());
    }
    registration.enabled = enabled;
    let approval = &mut registration.approval;
    approval.approved = false;
    approval.executable_sha256.clear();
    approval.manifest_sha256.clear();
    approval.launch_tuple_sha256.clear();
    for file in &mut approval.runtime_files {
        file.sha256.clear();
    }
    if enabled {
        let mut all: Vec<Registration> = load_all(&home)?
            .into_iter()
            .filter(|r| r.registration_id != registration.registration_id)
            .collect();
        all.push(registration.clone());
        check_uniqueness(&all).map_err(|e| fail("registration_conflict", e.to_string()))?;
    }
    replace(&path, &render(&registration))
        .map_err(|e| fail("registration_unwritable", e.to_string()))?;
    if enabled {
        println!(
            "enabled {id} (unapproved); next: libra-governor corporate-budget approve {id} \
             (preview), then approve {id} --yes --expect <fingerprint>"
        );
    } else {
        println!("disabled {id}");
    }
    Ok(())
}

// --- test ------------------------------------------------------------

fn call_failure(error: &CallError) -> Fail {
    fail("call_failed", error.to_string())
}

fn describe_json(described: &Frame<DescribeResult>) -> Value {
    let capabilities = &described.result.capabilities;
    json!({
        "capabilities": {
            "reserve": capabilities.reserve,
            "settle": capabilities.settle,
            "release": capabilities.release,
            "charge": capabilities.charge,
            "get": capabilities.get,
        },
        "accepted_bases": described.result.accepted_bases.iter().map(|b| clean(b.as_str())).collect::<Vec<_>>(),
        "max_hold": described.result.max_hold.as_str(),
    })
}

/// Contract s2 `verify`: the approved identity is re-measured (the client
/// refuses on drift) and one `describe` applies the capability gate. No
/// balance call, so it also works for a pool the authority has closed.
fn verify(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &["json"])?;
    let id = opts.id()?;
    let home = home()?;
    let (_, registration) = load_one(&home, id)?;
    if let Some(why) = untrusted(&registration) {
        return Err(fail("executable_untrusted", why));
    }
    let mut client = Client::new(registration, installation_id(&home, false)?);
    let described = client.describe().map_err(|e| call_failure(&e))?;
    if opts.switches.contains("json") {
        let doc = json!({
            "ok": true,
            "registration_id": id,
            "identity": "ok",
            "describe": describe_json(&described),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).expect("json serializes")
        );
    } else {
        println!("identity ok; describe ok: all capabilities present");
    }
    Ok(())
}

fn probe(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &["json"])?;
    let id = opts.id()?;
    let home = home()?;
    let (_, registration) = load_one(&home, id)?;
    if let Some(why) = untrusted(&registration) {
        return Err(fail("executable_untrusted", why));
    }
    let mut client = Client::new(registration, installation_id(&home, false)?);

    let described = client.describe().map_err(|e| call_failure(&e))?;
    let balance = client.balance().map_err(|e| call_failure(&e))?;
    let figures = balance
        .envelope
        .balance
        .as_ref()
        .ok_or_else(|| fail("call_failed", "balance response carried no balance"))?;
    let doc = json!({
        "ok": true,
        "registration_id": id,
        "describe": describe_json(&described),
        "balance": {
            "authority_id": clean(balance.envelope.authority_id.as_str()),
            "scope": {
                "kind": serde_json::to_value(balance.envelope.scope.kind).unwrap_or(Value::Null),
                "id": clean(balance.envelope.scope.id.as_str()),
                "display": clean(&balance.envelope.scope.display),
            },
            "window": {
                "id": clean(balance.envelope.window.id.as_str()),
                "kind": serde_json::to_value(balance.envelope.window.kind).unwrap_or(Value::Null),
            },
            "limit": figures.limit.as_str(),
            "spent_settled": figures.spent_settled.as_str(),
            "held_active": figures.held_active.as_str(),
            "spent_other": figures.spent_other.as_str(),
            "remaining": figures.remaining.as_str(),
            "version": figures.version.as_str(),
            "as_of": clean(balance.envelope.as_of.as_str()),
        },
    });
    if opts.switches.contains("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&doc).expect("json serializes")
        );
    } else {
        println!("describe ok: all capabilities present");
        println!(
            "balance ok: scope {} window {} limit {} remaining {} (authority as of {})",
            doc["balance"]["scope"]["display"]
                .as_str()
                .unwrap_or_default(),
            doc["balance"]["window"]["id"].as_str().unwrap_or_default(),
            figures.limit.as_str(),
            figures.remaining.as_str(),
            doc["balance"]["as_of"].as_str().unwrap_or_default(),
        );
    }
    Ok(())
}

// --- rotate-installation-id -------------------------------------------

fn rotate(args: &[String]) -> Outcome<()> {
    let opts = Opts::parse(args, &[], &[])?;
    if !opts.positional.is_empty() {
        return Err(usage("rotate-installation-id takes no arguments"));
    }
    let state_dir = state_dir()?;
    let socket = libra_governor_daemon::paths::socket_path()
        .map_err(|e| fail("no_state_directory", e.to_string()))?;
    // This process opens the ledger itself; a live daemon would hold the old
    // installation id in memory and keep admitting under it.
    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        return Err(fail(
            "rotate_refused_daemon_running",
            "the daemon is running; stop it first with `libra-governor daemon stop`",
        ));
    }
    let ledger_path = libra_governor_daemon::paths::ledger_path()
        .map_err(|e| fail("no_state_directory", e.to_string()))?;
    if !ledger_path.exists() {
        return Err(fail("ledger_missing", "no ledger in the state directory"));
    }
    let runtime = SharedBudgetRuntime::new(LoadedSharedBudget::load(&state_dir));
    let mut ledger =
        LedgerStore::open(&ledger_path).map_err(|e| fail("ledger_unavailable", e.to_string()))?;
    match rotate_installation_id(&mut ledger, &runtime) {
        Ok(fresh) => {
            println!("rotated installation id; new id {fresh}");
            Ok(())
        }
        Err(RotateError::Undrained(reason)) => Err(fail("rotate_refused_undrained", reason)),
        Err(RotateError::NotEnterprise) => Err(fail(
            "rotate_refused_not_enterprise",
            "no enterprise block is in force",
        )),
        Err(other) => Err(fail("rotate_failed", other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 501;

    fn facts(uid: u32, gid: u32, mode: u32) -> Facts {
        Facts { uid, gid, mode }
    }

    #[test]
    fn own_and_root_files_are_trusted() {
        assert_eq!(judge(&facts(ME, 20, 0o100755), false, ME), None);
        assert_eq!(judge(&facts(0, 0, 0o100755), false, ME), None);
        assert_eq!(judge(&facts(ME, 20, 0o040700), true, ME), None);
    }

    #[test]
    fn another_owner_is_refused_even_when_not_writable() {
        assert_eq!(
            judge(&facts(502, 20, 0o100755), false, ME),
            Some("not_owned_by_trusted_user")
        );
        assert_eq!(
            judge(&facts(502, 0, 0o041777), true, ME),
            Some("not_owned_by_trusted_user")
        );
    }

    #[test]
    fn setuid_setgid_and_world_writable_files_are_refused() {
        assert_eq!(
            judge(&facts(ME, 20, 0o104755), false, ME),
            Some("setuid_or_setgid")
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o102755), false, ME),
            Some("setuid_or_setgid")
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o100757), false, ME),
            Some("world_writable")
        );
        // The sticky bit does not excuse a world-writable file.
        assert_eq!(
            judge(&facts(ME, 20, 0o101757), false, ME),
            Some("world_writable")
        );
    }

    #[test]
    fn group_write_needs_a_root_only_group() {
        assert_eq!(
            judge(&facts(ME, 20, 0o100775), false, ME),
            Some("group_writable")
        );
        assert_eq!(judge(&facts(ME, 0, 0o100775), false, ME), None);
        let admin = judge(&facts(ME, 80, 0o100775), false, ME);
        if cfg!(target_os = "macos") {
            assert_eq!(admin, None);
        } else {
            assert_eq!(admin, Some("group_writable"));
        }
    }

    #[test]
    fn directories_follow_the_tmp_rule() {
        // /tmp: root-owned, sticky, world-writable.
        assert_eq!(judge(&facts(0, 0, 0o041777), true, ME), None);
        assert_eq!(judge(&facts(ME, 20, 0o041777), true, ME), None);
        assert_eq!(
            judge(&facts(0, 0, 0o040777), true, ME),
            Some("world_writable")
        );
        assert_eq!(
            judge(&facts(ME, 20, 0o040775), true, ME),
            Some("group_writable")
        );
        // A setgid directory is ordinary.
        assert_eq!(judge(&facts(ME, 20, 0o042755), true, ME), None);
    }

    #[test]
    fn the_directory_holding_a_symlink_on_the_path_is_judged_too() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let writable = root.path().join("a");
        let real = root.path().join("b");
        fs::create_dir(&writable).unwrap();
        fs::create_dir(&real).unwrap();
        let exe = real.join("exe");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&real, writable.join("link")).unwrap();
        let through_link = writable.join("link").join("exe");
        let path = through_link.to_str().unwrap();

        // `a` is private: the link's own directory is fine.
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(untrusted_file("executable", path), None);

        // `a` becomes world-writable (not sticky): anyone could repoint the
        // link, and neither canonical path (`b/exe`) passes through `a`.
        fs::set_permissions(&writable, fs::Permissions::from_mode(0o777)).unwrap();
        let why = untrusted_file("executable", path).expect("a writable link directory is refused");
        assert!(why.starts_with("world_writable: directory"), "{why}");
    }

    #[test]
    fn a_directory_holding_a_symlink_further_along_a_chain_is_judged() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("c");
        let hop = root.path().join("m");
        let real = root.path().join("b");
        for dir in [&private, &hop, &real] {
            fs::create_dir(dir).unwrap();
        }
        let exe = real.join("exe");
        fs::write(&exe, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        // c/l1 -> m/l2 -> b: `m` holds the second link and is on neither the
        // written path (c/l1/exe) nor the canonical one (b/exe).
        symlink(&real, hop.join("l2")).unwrap();
        symlink(hop.join("l2"), private.join("l1")).unwrap();
        let path_buf = private.join("l1").join("exe");
        let path = path_buf.to_str().unwrap();

        fs::set_permissions(&hop, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(untrusted_file("executable", path), None);
        fs::set_permissions(&hop, fs::Permissions::from_mode(0o777)).unwrap();
        let why =
            untrusted_file("executable", path).expect("the second link's directory is refused");
        assert!(why.starts_with("world_writable: directory"), "{why}");
    }

    #[test]
    fn a_symlink_loop_is_refused_not_followed_forever() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        symlink(&b, &a).unwrap();
        symlink(&a, &b).unwrap();
        assert_eq!(
            directories_on_path(&a.join("exe")),
            Err(()),
            "a loop exceeds the hop limit"
        );
    }
}
