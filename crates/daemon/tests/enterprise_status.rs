//! HORO-2570 P8: the enterprise status view and the doctor's registration and
//! identity checks. Files and ledger only; no connector is ever run.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use corporate_budget::identity;
use corporate_budget::registration::Registration;
use libra_governor_daemon::enterprise_budget::{self, CheckLevel, DoctorCheck};
use libra_governor_daemon::shared_budget::SharedBudgetRuntime;
use libra_governor_ledger::LedgerStore;
use serde_json::json;

const REGISTRATION_ID: &str = "acme-ai-budget";

fn registration(executable: &Path, approved: bool) -> Registration {
    let value = json!({
        "capability": "corporate_budget_authority",
        "contract_version": "libra.corporate-budget/0.1",
        "registration_id": REGISTRATION_ID,
        "connector_id": "com.example.budget-connector",
        "connector_version": "1.2.0",
        "enabled": true,
        "transport": {
            "kind": "oneshot_stdio",
            "executable": executable.to_str().unwrap(),
            "args": [],
            "environment": {"LANG": "C.UTF-8", "LC_ALL": "C.UTF-8"}
        },
        "timeout_ms": 1500,
        "binding": {
            "authority_id": "example-budget-api",
            "pool": {"account_fingerprint": "example-eng", "pool_alias": "ai-coding-usd"},
            "unit": "usd_cents",
            "amount_basis": "libra-list-price-equivalent-usd",
            "max_staleness_secs": 300,
            "lease_secs": 7200
        },
        "trust_mode": "budget_authority",
        "approval": {
            "approved": false, "revision": "1",
            "executable_sha256": "", "manifest_sha256": "", "launch_tuple_sha256": "",
            "runtime_files": [],
            "endpoint_owner": "Example FinOps",
            "consent": {"consented_by": "operator", "recorded_at_reference": "ticket-1"}
        }
    });
    let registration: Registration = serde_json::from_value(value).unwrap();
    if !approved {
        return registration;
    }
    let measured = identity::measure_identity(&registration).unwrap();
    identity::approve(registration, measured).unwrap()
}

/// The binding the daemon writes: inode and birth time of `corporate-budget/`.
fn write_binding(home: &Path) {
    let metadata = fs::metadata(home).unwrap();
    let btime = metadata
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(|| "none".to_string(), |d| d.as_nanos().to_string());
    let path = home.join("installation_binding");
    fs::write(&path, format!("v1 ino={} btime={btime}\n", metadata.ino())).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// A state dir with an enterprise block, a connector file that is never run,
/// and (optionally) its registration and identity files.
struct Fixture {
    dir: tempfile::TempDir,
    connector: std::path::PathBuf,
}

impl Fixture {
    fn new(approved: Option<bool>, identity_files: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("shared-budget.json"),
            format!(
                r#"{{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC","turn_hold_usd_cents":1000,"enterprise":{{"registration_id":"{REGISTRATION_ID}"}}}}"#
            ),
        )
        .unwrap();
        let connector = dir.path().join("connector.sh");
        // The marker proves whether the connector ever ran.
        fs::write(&connector, "#!/bin/sh\n/usr/bin/touch \"$0.ran\"\nexit 0\n").unwrap();
        fs::set_permissions(&connector, fs::Permissions::from_mode(0o755)).unwrap();
        let home = dir.path().join("corporate-budget");
        fs::create_dir_all(home.join("registrations")).unwrap();
        if let Some(approved) = approved {
            fs::write(
                home.join("registrations/acme.json"),
                serde_json::to_string(&registration(&connector, approved)).unwrap(),
            )
            .unwrap();
        }
        if identity_files {
            fs::write(
                home.join("installation_id"),
                "0b0d3a52-6a63-4c2e-9d34-0e8f5d3a1a11\n",
            )
            .unwrap();
            fs::write(home.join("lane_key"), "k".repeat(64)).unwrap();
            for name in ["installation_id", "lane_key"] {
                fs::set_permissions(home.join(name), fs::Permissions::from_mode(0o600)).unwrap();
            }
            write_binding(&home);
        }
        Self { dir, connector }
    }

    fn checks(&self) -> Vec<DoctorCheck> {
        enterprise_budget::doctor_checks(self.dir.path(), REGISTRATION_ID)
    }
}

fn message<'a>(checks: &'a [DoctorCheck], id: &str) -> &'a str {
    &checks.iter().find(|c| c.id == id).unwrap().message
}

fn level(checks: &[DoctorCheck], id: &str) -> CheckLevel {
    checks
        .iter()
        .find(|c| c.id == id)
        .unwrap_or_else(|| panic!("no check {id}"))
        .level
}

#[test]
fn a_healthy_registration_and_identity_pass_every_check() {
    let checks = Fixture::new(Some(true), true).checks();
    assert_eq!(checks.len(), 6);
    assert!(
        checks.iter().all(|c| c.level == CheckLevel::Ok),
        "{checks:?}"
    );
}

#[test]
fn an_untrusted_connector_is_a_doctor_error_and_nothing_is_spawned() {
    let fixture = Fixture::new(Some(true), true);
    let dir = fixture.dir.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
    let checks = fixture.checks();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(
        level(&checks, "enterprise_connector_trust"),
        CheckLevel::Error
    );
    // Only the mode moved: the digests still match, so no re-approval.
    assert_eq!(
        level(&checks, "enterprise_connector_digest"),
        CheckLevel::Ok
    );
    let message = message(&checks, "enterprise_connector_trust");
    assert!(message.contains("world_writable"), "{message}");
    assert!(message.contains("connector.sh"), "{message}");
    assert!(message.contains("corporate-budget verify"), "{message}");
    assert!(!dir.join("connector.sh.ran").exists());

    // Trusted again: the check passes.
    assert_eq!(
        level(&fixture.checks(), "enterprise_connector_trust"),
        CheckLevel::Ok
    );
    assert_eq!(
        level(
            &Fixture::new(None, true).checks(),
            "enterprise_connector_trust"
        ),
        CheckLevel::Warn
    );
}

#[test]
fn a_copied_state_directory_is_a_doctor_error() {
    let fixture = Fixture::new(Some(true), true);
    let copy = tempfile::tempdir().unwrap();
    let status = std::process::Command::new("/bin/cp")
        .arg("-R")
        .arg(fixture.dir.path().join("corporate-budget"))
        .arg(copy.path().join("corporate-budget"))
        .status()
        .unwrap();
    assert!(status.success());

    let checks = enterprise_budget::doctor_checks(copy.path(), REGISTRATION_ID);
    assert_eq!(
        level(&checks, "enterprise_installation_binding"),
        CheckLevel::Error
    );
    let message = message(&checks, "enterprise_installation_binding");
    assert!(
        message.contains("rotate-installation-id --abandon-copied-ops"),
        "{message}"
    );
    assert!(message.contains("daemon stop"), "{message}");
    // The original is untouched and still bound.
    assert_eq!(
        level(&fixture.checks(), "enterprise_installation_binding"),
        CheckLevel::Ok
    );

    // No id yet is a warning, not an error; a garbled binding is an error.
    let fresh = Fixture::new(Some(true), false);
    assert_eq!(
        level(&fresh.checks(), "enterprise_installation_binding"),
        CheckLevel::Warn
    );
    let home = fixture.dir.path().join("corporate-budget");
    fs::write(home.join("installation_binding"), "garbage").unwrap();
    assert_eq!(
        level(&fixture.checks(), "enterprise_installation_binding"),
        CheckLevel::Error
    );
}

#[test]
fn a_missing_registration_fails_and_its_digest_is_not_claimed_checked() {
    let checks = Fixture::new(None, true).checks();
    assert_eq!(level(&checks, "enterprise_registration"), CheckLevel::Error);
    assert_eq!(
        level(&checks, "enterprise_connector_digest"),
        CheckLevel::Warn
    );
}

#[test]
fn an_unapproved_registration_fails_with_a_fix() {
    let checks = Fixture::new(Some(false), true).checks();
    assert_eq!(level(&checks, "enterprise_registration"), CheckLevel::Error);
    assert_eq!(
        level(&checks, "enterprise_connector_digest"),
        CheckLevel::Warn
    );
    let message = &checks
        .iter()
        .find(|c| c.id == "enterprise_registration")
        .unwrap()
        .message;
    assert!(message.contains("corporate-budget"), "{message}");
}

#[test]
fn an_unreadable_registration_directory_fails() {
    let fixture = Fixture::new(Some(true), true);
    fs::write(
        fixture
            .dir
            .path()
            .join("corporate-budget/registrations/bad.json"),
        "{not json",
    )
    .unwrap();
    assert_eq!(
        level(&fixture.checks(), "enterprise_registration"),
        CheckLevel::Error
    );
}

#[test]
fn connector_drift_after_approval_fails_without_running_it() {
    let fixture = Fixture::new(Some(true), true);
    fs::write(&fixture.connector, "#!/bin/sh\necho drifted\n").unwrap();
    let checks = fixture.checks();
    assert_eq!(level(&checks, "enterprise_registration"), CheckLevel::Ok);
    assert_eq!(
        level(&checks, "enterprise_connector_digest"),
        CheckLevel::Error
    );
}

#[test]
fn a_missing_connector_file_fails_the_digest_check() {
    let fixture = Fixture::new(Some(true), true);
    fs::remove_file(&fixture.connector).unwrap();
    assert_eq!(
        level(&fixture.checks(), "enterprise_connector_digest"),
        CheckLevel::Error
    );
}

#[test]
fn identity_files_not_yet_created_warn_rather_than_pass() {
    let checks = Fixture::new(Some(true), false).checks();
    assert_eq!(
        level(&checks, "enterprise_installation_id"),
        CheckLevel::Warn
    );
    assert_eq!(level(&checks, "enterprise_lane_key"), CheckLevel::Warn);
}

#[test]
fn a_readable_lane_key_fails_and_a_readable_installation_id_warns() {
    let fixture = Fixture::new(Some(true), true);
    let home = fixture.dir.path().join("corporate-budget");
    for name in ["installation_id", "lane_key"] {
        fs::set_permissions(home.join(name), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let checks = fixture.checks();
    assert_eq!(level(&checks, "enterprise_lane_key"), CheckLevel::Error);
    assert_eq!(
        level(&checks, "enterprise_installation_id"),
        CheckLevel::Warn
    );
    let lane = checks
        .iter()
        .find(|c| c.id == "enterprise_lane_key")
        .unwrap();
    assert!(lane.message.contains("chmod 600"), "{}", lane.message);
    assert!(
        !lane.message.contains(&"k".repeat(8)),
        "the key must never be echoed"
    );
}

fn status_of(fixture: &Fixture) -> Option<libra_governor_protocol::EnterpriseStatus> {
    let rt = SharedBudgetRuntime::load(fixture.dir.path());
    let ledger = LedgerStore::open(fixture.dir.path().join("ledger.sqlite3")).unwrap();
    enterprise_budget::status_view(&ledger, &rt).unwrap()
}

#[test]
fn status_is_absent_without_an_enterprise_block() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("shared-budget.json"),
        r#"{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC","turn_hold_usd_cents":1000}"#,
    )
    .unwrap();
    let rt = SharedBudgetRuntime::load(dir.path());
    let ledger = LedgerStore::open(dir.path().join("ledger.sqlite3")).unwrap();
    assert!(enterprise_budget::status_view(&ledger, &rt)
        .unwrap()
        .is_none());
    let full = libra_governor_daemon::shared_budget::status(&ledger, &rt).unwrap();
    assert!(full.enterprise.is_none());
    assert!(serde_json::to_value(&full)
        .unwrap()
        .get("enterprise")
        .is_none());
}

#[test]
fn an_unapproved_registration_reports_unusable_with_the_label() {
    let status = status_of(&Fixture::new(Some(false), true)).unwrap();
    assert_eq!(status.connector_state, "unusable");
    assert_eq!(
        status.connector_detail.as_deref(),
        Some("registration_unapproved")
    );
    assert_eq!(status.freshness, "unavailable");
    assert_eq!(
        status.guarantee,
        "admission-bounded-cooperative-authority-reserved"
    );
}

#[test]
fn a_ready_registration_with_no_answer_yet_reports_unavailable() {
    let status = status_of(&Fixture::new(Some(true), true)).unwrap();
    assert_eq!(status.connector_state, "ready");
    assert_eq!(status.freshness, "unavailable");
    assert!(status.balance.is_none());
    assert_eq!(status.max_staleness_secs, Some(300));
    assert!(!status.breaker_open);
    assert_eq!(
        (
            status.mirror_backlog,
            status.rejected_ops,
            status.orphan_expiries.count
        ),
        (0, 0, 0)
    );
}

#[test]
fn doctor_fix_text_names_the_real_corporate_budget_commands() {
    let missing = Fixture::new(None, true).checks();
    assert!(message(&missing, "enterprise_registration")
        .contains("corporate-budget approve acme-ai-budget"));

    let unapproved = Fixture::new(Some(false), true).checks();
    assert!(message(&unapproved, "enterprise_registration")
        .contains("corporate-budget approve acme-ai-budget"));

    let disabled = Fixture::new(Some(true), true);
    let mut reg = registration(&disabled.connector, true);
    reg.enabled = false;
    fs::write(
        disabled
            .dir
            .path()
            .join("corporate-budget/registrations/acme.json"),
        serde_json::to_string(&reg).unwrap(),
    )
    .unwrap();
    let checks = disabled.checks();
    assert_eq!(level(&checks, "enterprise_registration"), CheckLevel::Error);
    let text = message(&checks, "enterprise_registration");
    assert!(
        text.contains("corporate-budget enable acme-ai-budget"),
        "{text}"
    );
    assert!(
        text.contains("corporate-budget approve acme-ai-budget"),
        "{text}"
    );
    assert!(!text.contains("\"enabled\""), "{text}");

    let drift = Fixture::new(Some(true), true);
    fs::write(&drift.connector, "#!/bin/sh\necho drifted\n").unwrap();
    assert!(message(&drift.checks(), "enterprise_connector_digest")
        .contains("corporate-budget approve acme-ai-budget"));
}
