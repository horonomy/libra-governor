//! End-to-end tests of `libra-governor corporate-budget` (HORO-2570 P9):
//! the real binary against an isolated `LIBRA_GOVERNOR_STATE_DIR` and a
//! fictional shell connector (`tests/fixtures/corporate_budget/connector.sh`).
//! Nothing here touches a network or a real credential.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use corporate_budget::identity;
use corporate_budget::registration::Registration;
use libra_governor_daemon::shared_budget::{self, SharedBudgetRuntime};
use libra_governor_domain::{PrincipalId, LOCAL_BUDGET_OWNER};
use libra_governor_ledger::LedgerStore;
use libra_governor_protocol::SharedBudgetOutcome;
use serde_json::{json, Value};

const REG: &str = "acme-ai-budget";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_libra-governor")
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Sandbox {
    _dir: tempfile::TempDir,
    state_dir: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        Self {
            _dir: dir,
            state_dir,
        }
    }

    fn run(&self, args: &[&str]) -> Out {
        let mut full = vec!["corporate-budget"];
        full.extend_from_slice(args);
        let output = Command::new(bin())
            .args(&full)
            .env("LIBRA_GOVERNOR_STATE_DIR", &self.state_dir)
            .output()
            .unwrap();
        Out {
            code: output.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    fn home(&self) -> PathBuf {
        self.state_dir.join("corporate-budget")
    }

    fn registration_file(&self) -> PathBuf {
        self.home().join(format!("registrations/{REG}.json"))
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.run(args);
        assert_eq!(out.code, 0, "{args:?}: {}", out.stderr);
        serde_json::from_str(&out.stdout).unwrap()
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn envelope(with_balance: bool, display: &str) -> Value {
    let mut envelope = json!({
        "authority_id": "example-budget-api",
        "pool": {"account_fingerprint": "example-eng", "pool_alias": "ai-coding-usd"},
        "scope": {"kind": "team", "id": "eng", "display": display},
        "principal": "installation-a",
        "unit": "usd_cents",
        "window": {"id": "2026-11", "kind": "calendar_month"},
        "as_of": "2026-11-16T12:00:00Z"
    });
    if with_balance {
        envelope["balance"] = json!({
            "limit": "50000", "spent_settled": "12000", "held_active": "3000",
            "spent_other": "500", "remaining": "34500", "version": "812"
        });
    }
    envelope
}

fn describe_frame(display: &str, get: bool) -> Value {
    json!({
        "contract_version": "libra.corporate-budget/0.1",
        "ok": true,
        "op": "describe",
        "envelope": envelope(false, display),
        "result": {
            "capabilities": {"reserve": true, "settle": true, "release": true,
                             "charge": true, "get": get},
            "accepted_bases": ["libra-list-price-equivalent-usd"],
            "max_hold": "100000"
        }
    })
}

fn balance_frame() -> Value {
    json!({
        "contract_version": "libra.corporate-budget/0.1",
        "ok": true,
        "op": "balance",
        "envelope": envelope(true, "Engineering"),
        "result": {}
    })
}

/// A fictional connector directory plus its sandbox.
struct Rig {
    sandbox: Sandbox,
    dir: tempfile::TempDir,
    script: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("connector.sh");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/corporate_budget/connector.sh"),
            &script,
        )
        .unwrap();
        let rig = Rig {
            sandbox: Sandbox::new(),
            dir,
            script,
        };
        rig.frame("describe", &describe_frame("Engineering", true));
        rig.frame("balance", &balance_frame());
        rig
    }

    fn frame(&self, op: &str, value: &Value) {
        fs::write(
            self.dir.path().join(format!("{op}.json")),
            serde_json::to_vec(value).unwrap(),
        )
        .unwrap();
    }

    fn capture(&self) -> PathBuf {
        self.dir.path().join("capture.txt")
    }

    fn register(&self) -> Out {
        self.register_as(REG, "ai-coding-usd")
    }

    fn register_as(&self, id: &str, alias: &str) -> Out {
        self.register_exe(id, alias, &self.script)
    }

    fn register_exe(&self, id: &str, alias: &str, executable: &Path) -> Out {
        let dir = self.dir.path().to_str().unwrap();
        let capture = self.capture();
        self.sandbox.run(&[
            "register",
            "--registration-id",
            id,
            "--connector-id",
            "com.example.budget-connector",
            "--connector-version",
            "1.2.0",
            "--executable",
            executable.to_str().unwrap(),
            "--arg",
            dir,
            "--arg",
            capture.to_str().unwrap(),
            "--authority-id",
            "example-budget-api",
            "--pool-fingerprint",
            "example-eng",
            "--pool-alias",
            alias,
            "--amount-basis",
            "libra-list-price-equivalent-usd",
            "--endpoint-owner",
            "Example FinOps",
            "--consented-by",
            "operator",
            "--consent-reference",
            "ticket-1",
        ])
    }

    fn approved(&self) {
        assert_eq!(self.register().code, 0);
        let out = self.approve_yes();
        assert_eq!(out.code, 0, "{}", out.stderr);
    }

    /// Approves an already registered registration.
    fn approved_after_register(&self) {
        let out = self.approve_yes();
        assert_eq!(out.code, 0, "{}", out.stderr);
    }

    /// The fingerprint a preview prints (approve exits 3 without `--yes`).
    fn fingerprint(&self) -> String {
        let out = self.sandbox.run(&["approve", REG]);
        assert_eq!(out.code, 3, "{}", out.stderr);
        fingerprint_of(&out)
    }

    fn approve_yes(&self) -> Out {
        let fingerprint = self.fingerprint();
        self.sandbox
            .run(&["approve", REG, "--yes", "--expect", &fingerprint])
    }

    /// Makes the connector wait inside its describe until [`Rig::open_gate`].
    fn close_gate(&self) {
        fs::write(self.dir.path().join("gate"), "").unwrap();
    }

    fn open_gate(&self) {
        fs::remove_file(self.dir.path().join("gate")).unwrap();
    }

    fn wait_for_requests(&self, count: usize) {
        for _ in 0..200 {
            if self.requests().len() >= count {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("the connector never received request {count}");
    }

    fn tamper(&self) {
        let mut script = fs::OpenOptions::new()
            .append(true)
            .open(&self.script)
            .unwrap();
        script.write_all(b"\n# tampered\n").unwrap();
    }

    /// Starts `approve --yes --expect` and returns once the connector is
    /// blocked inside describe.
    fn approve_in_flight(&self, fingerprint: &str) -> std::process::Child {
        self.close_gate();
        let before = self.requests().len();
        let child = Command::new(bin())
            .args([
                "corporate-budget",
                "approve",
                REG,
                "--yes",
                "--expect",
                fingerprint,
            ])
            .env("LIBRA_GOVERNOR_STATE_DIR", &self.sandbox.state_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        self.wait_for_requests(before + 1);
        child
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.capture())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn fingerprint_of(out: &Out) -> String {
    out.stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("measurement fingerprint: "))
        .expect("the preview prints a fingerprint")
        .to_owned()
}

fn sha256_of(path: &Path) -> String {
    let out = Command::new("shasum")
        .args(["-a", "256"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn register_writes_private_files_and_refuses_to_overwrite() {
    let rig = Rig::new();
    let out = rig.register();
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(mode(&rig.sandbox.registration_file()), 0o600);
    assert_eq!(mode(&rig.sandbox.home().join("installation_id")), 0o600);
    let before = fs::read(rig.sandbox.registration_file()).unwrap();

    let again = rig.register();
    assert_eq!(again.code, 1);
    assert!(
        again.stderr.contains("error: registration_exists:"),
        "{}",
        again.stderr
    );
    assert_eq!(fs::read(rig.sandbox.registration_file()).unwrap(), before);

    // A second enabled registration for the same pool is refused too.
    let clash = rig.register_as("other", "ai-coding-usd");
    assert_eq!(clash.code, 1);
    assert!(clash.stderr.contains("registration_conflict"));
    assert!(!rig.sandbox.home().join("registrations/other.json").exists());
}

#[test]
fn register_rejects_a_bad_registration_without_writing() {
    let rig = Rig::new();
    let out = rig.register_as("bad/id", "ai-coding-usd");
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("error: usage:"));
    assert!(!rig.sandbox.state_dir.join("corporate-budget").exists());

    let out = rig.sandbox.run(&["register", "--registration-id", "x"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("is required"));
}

#[test]
fn approve_without_confirmation_shows_the_measurement_and_writes_nothing() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let before = fs::read(rig.sandbox.registration_file()).unwrap();

    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 3);
    assert!(
        out.stderr.contains("error: confirmation_required:"),
        "{}",
        out.stderr
    );
    assert!(
        out.stdout.contains(&sha256_of(&rig.script)),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("capability gate: PASS"));
    assert_eq!(fs::read(rig.sandbox.registration_file()).unwrap(), before);
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "unapproved"
    );
}

#[test]
fn approve_with_confirmation_binds_the_measured_digests() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let out = rig.approve_yes();
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(mode(&rig.sandbox.registration_file()), 0o600);

    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert_eq!(shown["state"], "approved");
    assert_eq!(shown["identity_check"], "ok");
    assert_eq!(
        shown["registration"]["approval"]["executable_sha256"],
        sha256_of(&rig.script)
    );
    // Only describes (the preview and the confirmed run) were sent.
    let ops: Vec<_> = rig.requests().iter().map(|r| r["op"].clone()).collect();
    assert_eq!(ops, [json!("describe"), json!("describe")]);
}

#[test]
fn approve_refuses_when_describe_fails() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();
    fs::remove_file(rig.dir.path().join("describe.json")).unwrap();
    let before = fs::read(rig.sandbox.registration_file()).unwrap();

    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: describe_failed:"),
        "{}",
        out.stderr
    );
    assert_eq!(fs::read(rig.sandbox.registration_file()).unwrap(), before);
}

#[test]
fn approve_refuses_when_the_capability_gate_fails() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();
    rig.frame("describe", &describe_frame("Engineering", false));
    let before = fs::read(rig.sandbox.registration_file()).unwrap();

    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: capability_gate_failed:"),
        "{}",
        out.stderr
    );
    assert_eq!(fs::read(rig.sandbox.registration_file()).unwrap(), before);
}

#[test]
fn a_connector_change_after_approval_is_drift_and_fails_closed() {
    let rig = Rig::new();
    rig.approved();
    let mut script = fs::OpenOptions::new()
        .append(true)
        .open(&rig.script)
        .unwrap();
    script.write_all(b"\n# tampered\n").unwrap();
    let spawned = rig.requests().len();

    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert!(
        shown["identity_check"]
            .as_str()
            .unwrap()
            .starts_with("drift:"),
        "{shown}"
    );
    let out = rig.sandbox.run(&["test", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("error: call_failed:"), "{}", out.stderr);
    assert_eq!(
        rig.requests().len(),
        spawned,
        "a drifted connector must be refused before it is ever spawned"
    );
}

#[test]
fn test_sends_describe_and_balance_only() {
    let rig = Rig::new();
    rig.approved();
    let before = rig.requests().len();

    let doc = rig.sandbox.json(&["test", REG, "--json"]);
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["registration_id"], REG);
    assert_eq!(doc["describe"]["capabilities"]["reserve"], true);
    assert_eq!(doc["describe"]["max_hold"], "100000");
    assert_eq!(doc["balance"]["remaining"], "34500");
    assert_eq!(doc["balance"]["window"]["id"], "2026-11");
    assert_eq!(doc["balance"]["scope"]["display"], "Engineering");

    let ops: Vec<_> = rig.requests()[before..]
        .iter()
        .map(|r| r["op"].clone())
        .collect();
    assert_eq!(ops, [json!("describe"), json!("balance")]);

    let human = rig.sandbox.run(&["test", REG]);
    assert_eq!(human.code, 0);
    assert!(human.stdout.contains("balance ok"));
}

#[test]
fn verify_rechecks_identity_and_sends_describe_only() {
    let rig = Rig::new();
    rig.approved();
    let before = rig.requests().len();
    // verify needs no balance, unlike test.
    fs::remove_file(rig.dir.path().join("balance.json")).unwrap();

    let doc = rig.sandbox.json(&["verify", REG, "--json"]);
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["identity"], "ok");
    assert_eq!(doc["registration_id"], REG);
    assert!(doc.get("balance").is_none());
    assert_eq!(doc["describe"]["capabilities"]["get"], true);
    assert_eq!(doc["describe"]["max_hold"], "100000");

    let ops: Vec<_> = rig.requests()[before..]
        .iter()
        .map(|r| r["op"].clone())
        .collect();
    assert_eq!(ops, [json!("describe")]);
    let human = rig.sandbox.run(&["verify", REG]);
    assert_eq!(human.code, 0);
    assert!(human.stdout.contains("identity ok"));

    let tested = rig.sandbox.run(&["test", REG]);
    assert_eq!(tested.code, 1);
}

#[test]
fn verify_describe_section_matches_test() {
    let rig = Rig::new();
    rig.approved();
    let verified = rig.sandbox.json(&["verify", REG, "--json"]);
    let tested = rig.sandbox.json(&["test", REG, "--json"]);
    assert_eq!(verified["describe"], tested["describe"]);
}

#[test]
fn verify_fails_closed_on_drift_and_when_not_approved() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let out = rig.sandbox.run(&["verify", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("error: call_failed:"), "{}", out.stderr);

    rig.approved_after_register();
    rig.tamper();
    let spawned = rig.requests().len();
    let out = rig.sandbox.run(&["verify", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("error: call_failed:"), "{}", out.stderr);
    assert_eq!(
        rig.requests().len(),
        spawned,
        "a drifted connector must be refused before it is ever spawned"
    );
}

#[test]
fn list_and_show_json_shapes_carry_no_secrets() {
    let rig = Rig::new();
    rig.approved();
    let list = rig.sandbox.json(&["list", "--json"]);
    let entry = &list["registrations"][0];
    assert_eq!(entry["registration_id"], REG);
    assert_eq!(entry["state"], "approved");
    assert_eq!(entry["pool"], "example-eng/ai-coding-usd");
    assert_eq!(list["invalid"], json!([]));

    let human = rig.sandbox.run(&["list"]);
    assert!(human.stdout.starts_with(REG));

    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert_eq!(shown["registration"]["registration_id"], REG);
    assert_eq!(
        shown["registration"]["capability"],
        "corporate_budget_authority"
    );

    // None of these views prints the installation id (register created it).
    let installation = fs::read_to_string(rig.sandbox.home().join("installation_id"))
        .expect("register created the installation id");
    let installation = installation.trim();
    assert!(!installation.is_empty());
    let mut seen = vec![human.stdout.clone(), human.stderr.clone()];
    for args in [
        &["list", "--json"][..],
        &["show", REG][..],
        &["show", REG, "--json"][..],
    ] {
        let out = rig.sandbox.run(args);
        seen.push(out.stdout);
        seen.push(out.stderr);
    }
    for text in &seen {
        assert!(!text.contains(installation), "{text}");
    }
}

#[test]
fn unreadable_and_oversized_files_are_reported_not_trusted() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let path = rig.sandbox.registration_file();

    fs::write(&path, "{").unwrap();
    let out = rig.sandbox.run(&["show", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("error: registration_unreadable:"));
    let listed = rig.sandbox.run(&["list", "--json"]);
    assert_eq!(listed.code, 1);
    let doc: Value = serde_json::from_str(&listed.stdout).unwrap();
    assert_eq!(doc["invalid"].as_array().unwrap().len(), 1);

    fs::write(&path, vec![b' '; 70_000]).unwrap();
    let out = rig.sandbox.run(&["show", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("exceeds"), "{}", out.stderr);

    let missing = rig.sandbox.run(&["show", "nope"]);
    assert_eq!(missing.code, 1);
    assert!(missing.stderr.contains("error: registration_missing:"));
}

#[test]
fn disable_and_enable_clear_the_approval() {
    let rig = Rig::new();
    rig.approved();

    let out = rig.sandbox.run(&["disable", REG]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(mode(&rig.sandbox.registration_file()), 0o600);
    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert_eq!(shown["state"], "disabled");
    assert_eq!(shown["registration"]["approval"]["approved"], false);
    assert_eq!(shown["registration"]["approval"]["manifest_sha256"], "");
    assert_eq!(rig.sandbox.run(&["test", REG]).code, 1);
    // Approving a disabled registration is refused.
    let refused = rig.sandbox.run(&["approve", REG, "--yes"]);
    assert!(refused.stderr.contains("registration_disabled"));

    assert_eq!(rig.sandbox.run(&["enable", REG]).code, 0);
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "unapproved"
    );
    assert_eq!(rig.approve_yes().code, 0);
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "approved"
    );

    // Enabling an already enabled registration keeps its approval.
    assert_eq!(rig.sandbox.run(&["enable", REG]).code, 0);
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "approved"
    );
}

#[test]
fn hostile_connector_text_is_sanitized_and_bounded() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let hostile = "\u{1b}[31mEVIL\u{1b}[0m\u{7}\r\nowned";
    rig.frame("describe", &describe_frame(hostile, true));

    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 3);
    let fingerprint = fingerprint_of(&out);
    assert!(!out.stdout.contains('\u{1b}'));
    assert!(!out.stdout.contains('\u{7}'));
    assert!(!out.stdout.contains('\r'));
    assert!(out.stdout.contains("EVILowned"), "{}", out.stdout);

    // A failure caused by connector-controlled text stays on one clean line.
    let mut bad = describe_frame(hostile, true);
    bad["contract_version"] = json!(format!("\u{1b}[31m{}\nsecond line", "v".repeat(500)));
    rig.frame("describe", &bad);
    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 1);
    // The error this test is about, not a stale fingerprint: the display is
    // unchanged, so only the hostile contract_version can have failed it.
    assert!(
        out.stderr.contains("error: describe_failed:"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains('\u{1b}'));
    assert_eq!(out.stderr.trim_end().lines().count(), 1, "{}", out.stderr);
    assert!(out.stderr.len() < 400);
}

#[test]
fn rotate_refuses_without_a_ledger_or_an_enterprise_block() {
    let sandbox = Sandbox::new();
    let out = sandbox.run(&["rotate-installation-id"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: ledger_missing:"),
        "{}",
        out.stderr
    );

    fs::create_dir_all(&sandbox.state_dir).unwrap();
    LedgerStore::open(sandbox.state_dir.join("ledger.sqlite3")).unwrap();
    let out = sandbox.run(&["rotate-installation-id"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: rotate_refused_not_enterprise:"),
        "{}",
        out.stderr
    );
}

#[test]
fn approve_yes_is_bound_to_the_previewed_measurement() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();
    let before = fs::read(rig.sandbox.registration_file()).unwrap();

    let bare = rig.sandbox.run(&["approve", REG, "--yes"]);
    assert_eq!(bare.code, 3);
    assert!(bare.stderr.contains("--expect"), "{}", bare.stderr);

    let wrong = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", "00"]);
    assert_eq!(wrong.code, 1);
    assert!(wrong
        .stderr
        .contains("error: identity_changed_since_preview:"));

    // The connector changes after the preview: the old fingerprint is refused.
    rig.tamper();
    let stale = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(stale.code, 1);
    assert!(stale
        .stderr
        .contains("error: identity_changed_since_preview:"));
    assert_eq!(fs::read(rig.sandbox.registration_file()).unwrap(), before);
    assert_ne!(rig.fingerprint(), fingerprint);
}

#[test]
fn approve_yes_is_refused_when_the_described_scope_changes() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();

    rig.frame("describe", &describe_frame("Another team", true));
    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("error: identity_changed_since_preview:"),
        "{}",
        out.stderr
    );
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "unapproved"
    );

    // Unchanged again: the same fingerprint is accepted.
    rig.frame("describe", &describe_frame("Engineering", true));
    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 0, "{}", out.stderr);
}

#[test]
fn approve_yes_is_refused_when_the_endpoint_owner_changes() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();

    let file = rig.sandbox.registration_file();
    let mut doc: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    doc["approval"]["endpoint_owner"] = json!("Someone Else");
    fs::write(&file, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

    let out = rig
        .sandbox
        .run(&["approve", REG, "--yes", "--expect", &fingerprint]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("error: identity_changed_since_preview:"),
        "{}",
        out.stderr
    );
}

#[test]
fn verify_and_test_refuse_an_untrusted_connector() {
    let rig = Rig::new();
    rig.approved();
    fs::set_permissions(&rig.script, fs::Permissions::from_mode(0o757)).unwrap();
    let spawned = rig.requests().len();
    for command in ["verify", "test"] {
        let out = rig.sandbox.run(&[command, REG]);
        assert_eq!(out.code, 1, "{command}");
        assert!(
            out.stderr
                .contains("executable_untrusted: world_writable: executable"),
            "{command}: {}",
            out.stderr
        );
    }
    assert_eq!(
        rig.requests().len(),
        spawned,
        "an untrusted connector must be refused before it is ever spawned"
    );
}

#[test]
fn a_connector_change_while_approving_is_refused() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();
    let child = rig.approve_in_flight(&fingerprint);
    rig.tamper();
    rig.open_gate();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: identity_changed_during_approval:"),
        "{stderr}"
    );
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["state"],
        "unapproved"
    );
}

#[test]
fn a_concurrent_disable_is_not_overwritten_by_approve() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let fingerprint = rig.fingerprint();
    let child = rig.approve_in_flight(&fingerprint);
    assert_eq!(rig.sandbox.run(&["disable", REG]).code, 0);
    rig.open_gate();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error: registration_changed_during_approval:"),
        "{stderr}"
    );
    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert_eq!(shown["state"], "disabled");
    assert_eq!(shown["registration"]["approval"]["approved"], false);
}

#[test]
fn concurrent_registrations_do_not_lose_updates() {
    let rig = Rig::new();
    std::thread::scope(|scope| {
        for i in 0..6 {
            let rig = &rig;
            scope.spawn(move || {
                let out = rig.register_as(&format!("reg-{i}"), &format!("pool-{i}"));
                assert_eq!(out.code, 0, "{}", out.stderr);
            });
        }
    });
    let list = rig.sandbox.json(&["list", "--json"]);
    assert_eq!(list["registrations"].as_array().unwrap().len(), 6);
    assert_eq!(list["invalid"], json!([]));
}

#[test]
fn approve_refuses_untrusted_connector_files() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);

    fs::set_permissions(&rig.script, fs::Permissions::from_mode(0o757)).unwrap();
    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("executable_untrusted: world_writable: executable"),
        "{}",
        out.stderr
    );
    assert_eq!(
        rig.requests().len(),
        0,
        "an untrusted connector must be refused before it is ever spawned"
    );
    let shown = rig.sandbox.json(&["show", REG, "--json"]);
    assert!(shown["trust_check"]
        .as_str()
        .unwrap()
        .starts_with("untrusted:"));

    fs::set_permissions(&rig.script, fs::Permissions::from_mode(0o4755)).unwrap();
    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("setuid_or_setgid"), "{}", out.stderr);

    // Group-writable by a group that is not root-only (skipped when the
    // files already belong to such a group, e.g. under root).
    fs::set_permissions(&rig.script, fs::Permissions::from_mode(0o775)).unwrap();
    let gid = fs::metadata(&rig.script).unwrap().gid();
    if gid != 0 && gid != 80 {
        let out = rig.sandbox.run(&["approve", REG]);
        assert_eq!(out.code, 1);
        assert!(
            out.stderr
                .contains("executable_untrusted: group_writable: executable"),
            "{}",
            out.stderr
        );
    }

    fs::set_permissions(&rig.script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(rig.sandbox.run(&["approve", REG]).code, 3);
    assert_eq!(
        rig.sandbox.json(&["show", REG, "--json"])["trust_check"],
        "ok"
    );
}

#[test]
fn approve_refuses_a_world_writable_directory_but_allows_a_sticky_one() {
    let rig = Rig::new();
    let wide = rig.dir.path().join("wide");
    fs::create_dir(&wide).unwrap();
    let script = wide.join("connector.sh");
    fs::copy(&rig.script, &script).unwrap();
    assert_eq!(rig.register_exe(REG, "ai-coding-usd", &script).code, 0);

    fs::set_permissions(&wide, fs::Permissions::from_mode(0o777)).unwrap();
    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("world_writable: directory"),
        "{}",
        out.stderr
    );

    fs::set_permissions(&wide, fs::Permissions::from_mode(0o1777)).unwrap();
    assert_eq!(rig.sandbox.run(&["approve", REG]).code, 3);
}

#[test]
fn a_symlinked_executable_is_shown_with_its_canonical_path() {
    let rig = Rig::new();
    let link = rig.dir.path().join("link.sh");
    std::os::unix::fs::symlink(&rig.script, &link).unwrap();
    assert_eq!(rig.register_exe(REG, "ai-coding-usd", &link).code, 0);

    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 3, "{}", out.stderr);
    let canonical = fs::canonicalize(&rig.script).unwrap();
    assert!(
        out.stdout.contains("a symlink is involved"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains(canonical.to_str().unwrap()),
        "{}",
        out.stdout
    );
}

#[test]
fn the_approve_preview_shows_the_full_executable_path() {
    let rig = Rig::new();
    let long = rig.dir.path().join("d".repeat(90));
    fs::create_dir(&long).unwrap();
    let script = long.join("connector.sh");
    fs::copy(&rig.script, &script).unwrap();
    assert_eq!(rig.register_exe(REG, "ai-coding-usd", &script).code, 0);
    let out = rig.sandbox.run(&["approve", REG]);
    assert_eq!(out.code, 3, "{}", out.stderr);
    assert!(
        out.stdout.contains(script.to_str().unwrap()),
        "{}",
        out.stdout
    );
}

#[test]
fn register_rejects_a_relative_executable() {
    let rig = Rig::new();
    let out = rig.register_exe(REG, "ai-coding-usd", Path::new("relative/connector.sh"));
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: invalid_registration:"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("absolute path"), "{}", out.stderr);
    assert!(!rig.sandbox.registration_file().exists());
}

#[test]
fn symlinked_stores_and_files_are_refused() {
    let rig = Rig::new();
    assert_eq!(rig.register().code, 0);
    let file = rig.sandbox.registration_file();

    let copy = rig.dir.path().join("copy.txt");
    fs::copy(&file, &copy).unwrap();
    fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&copy, &file).unwrap();
    let out = rig.sandbox.run(&["show", REG]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: registration_unreadable:"),
        "{}",
        out.stderr
    );
    fs::remove_file(&file).unwrap();
    fs::copy(&copy, &file).unwrap();

    let registrations = rig.sandbox.home().join("registrations");
    let moved = rig.sandbox.home().join("moved");
    fs::rename(&registrations, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &registrations).unwrap();
    let out = rig.sandbox.run(&["show", REG]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: path_is_symlink:"),
        "{}",
        out.stderr
    );
    fs::remove_file(&registrations).unwrap();
    fs::rename(&moved, &registrations).unwrap();

    let home = rig.sandbox.home();
    let real = rig.sandbox.state_dir.join("real-home");
    fs::rename(&home, &real).unwrap();
    std::os::unix::fs::symlink(&real, &home).unwrap();
    let out = rig.sandbox.run(&["list"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: path_is_symlink:"),
        "{}",
        out.stderr
    );
}

#[test]
fn rotate_refuses_while_the_daemon_socket_answers() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.state_dir).unwrap();
    let socket = sandbox.state_dir.join("daemon.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

    let out = sandbox.run(&["rotate-installation-id"]);
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("error: rotate_refused_daemon_running:"),
        "{}",
        out.stderr
    );

    // A stale socket file nobody listens on does not count as a daemon.
    drop(listener);
    let out = sandbox.run(&["rotate-installation-id"]);
    assert!(
        out.stderr.contains("error: ledger_missing:"),
        "{}",
        out.stderr
    );
}

fn python() -> String {
    for candidate in [
        "/opt/homebrew/bin/python3",
        "/usr/local/bin/python3",
        "/Library/Developer/CommandLineTools/usr/bin/python3",
        "/usr/bin/python3",
    ] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    panic!("python3 is required by this test and was not found")
}

/// A state directory with an enterprise block, an approved registration for
/// the fake authority, and one admitted hold under the current id. The
/// returned directory holds the connector and must outlive the sandbox.
fn admitted_enterprise_sandbox() -> (Sandbox, tempfile::TempDir) {
    let sandbox = Sandbox::new();
    let root = tempfile::tempdir().unwrap();
    let authority =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../daemon/tests/fixtures/fake_authority.py");
    let wrapper = root.path().join("connector.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec \"{}\" -I -S \"{}\" \"$@\"\n",
            python(),
            authority.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let state_file = root.path().join("authority.json");
    let control_file = root.path().join("control.json");

    fs::create_dir_all(&sandbox.state_dir).unwrap();
    fs::write(
        sandbox.state_dir.join("shared-budget.json"),
        format!(
            r#"{{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC","turn_hold_usd_cents":1000,"enterprise":{{"registration_id":"{REG}"}}}}"#
        ),
    )
    .unwrap();
    let registration: Registration = serde_json::from_value(json!({
        "capability": "corporate_budget_authority",
        "contract_version": "libra.corporate-budget/0.1",
        "registration_id": REG,
        "connector_id": "com.example.budget-connector",
        "connector_version": "1.2.0",
        "enabled": true,
        "transport": {
            "kind": "oneshot_stdio",
            "executable": wrapper.to_str().unwrap(),
            "args": [state_file.to_str().unwrap(), control_file.to_str().unwrap()],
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
    }))
    .unwrap();
    let measured = identity::measure_identity(&registration).unwrap();
    let approved = identity::approve(registration, measured).unwrap();
    let registrations = sandbox.home().join("registrations");
    fs::create_dir_all(&registrations).unwrap();
    fs::write(
        registrations.join(format!("{REG}.json")),
        serde_json::to_string_pretty(&approved).unwrap(),
    )
    .unwrap();

    // A real admission books a hold under the current installation id.
    let runtime = SharedBudgetRuntime::load(&sandbox.state_dir);
    let mut ledger = LedgerStore::open(sandbox.state_dir.join("ledger.sqlite3")).unwrap();
    let admitted =
        shared_budget::admit(&mut ledger, &runtime, "s1", None, Some("p1"), None).unwrap();
    assert!(
        matches!(admitted, SharedBudgetOutcome::Allowed { .. }),
        "{admitted:?}"
    );
    (sandbox, root)
}

#[test]
fn rotate_refuses_while_a_hold_is_active_and_prints_the_reason() {
    let (sandbox, _root) = admitted_enterprise_sandbox();
    let id_file = sandbox.home().join("installation_id");
    let old = fs::read_to_string(&id_file).unwrap();

    let out = sandbox.run(&["rotate-installation-id"]);
    assert_eq!(out.code, 1, "{}", out.stdout);
    assert!(
        out.stderr
            .contains("error: rotate_refused_undrained: an active hold"),
        "{}",
        out.stderr
    );
    assert_eq!(fs::read_to_string(&id_file).unwrap(), old);
}

fn copy_tree(from: &Path, to: &Path) {
    let status = Command::new("/bin/cp")
        .arg("-R")
        .arg(from)
        .arg(to)
        .status()
        .unwrap();
    assert!(status.success());
}

/// A sandbox over a `cp -R` of `original`'s state directory.
fn copied_sandbox(original: &Sandbox) -> Sandbox {
    let copy = Sandbox::new();
    copy_tree(&original.state_dir, &copy.state_dir);
    copy
}

#[test]
fn rotate_on_a_copy_needs_the_abandon_flag() {
    let (original, _root) = admitted_enterprise_sandbox();
    // Settle the hold so the copy carries a settle owed under the original's id.
    {
        let mut ledger = LedgerStore::open(original.state_dir.join("ledger.sqlite3")).unwrap();
        let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
        let hold = ledger
            .hold_for_prompt(&principal, "s1", "p1")
            .unwrap()
            .expect("the admitted prompt has a hold");
        ledger
            .settle_shared(hold, Some(300), time::OffsetDateTime::now_utc())
            .unwrap();
    }
    let copy = copied_sandbox(&original);
    let id_file = copy.home().join("installation_id");
    let old = fs::read_to_string(&id_file).unwrap();

    let refused = copy.run(&["rotate-installation-id"]);
    assert_eq!(refused.code, 3, "{}", refused.stderr);
    assert!(
        refused.stderr.contains("error: rotate_refused_cloned:"),
        "{}",
        refused.stderr
    );
    assert_eq!(
        fs::read_to_string(&id_file).unwrap(),
        old,
        "nothing changed"
    );

    // The original is not a copy: the flag is refused there.
    let not_copy = original.run(&["rotate-installation-id", "--abandon-copied-ops"]);
    assert_eq!(not_copy.code, 1, "{}", not_copy.stderr);
    assert!(
        not_copy
            .stderr
            .contains("error: rotate_refused_not_cloned:"),
        "{}",
        not_copy.stderr
    );

    let done = copy.run(&["rotate-installation-id", "--abandon-copied-ops"]);
    assert_eq!(done.code, 0, "{}", done.stderr);
    assert!(done.stdout.contains("abandoned "), "{}", done.stdout);
    assert!(
        done.stdout.contains("rotated installation id; new id "),
        "{}",
        done.stdout
    );
    assert_ne!(fs::read_to_string(&id_file).unwrap(), old);
    assert_eq!(mode(&id_file), 0o600);
    assert_eq!(mode(&copy.home().join("lane_key")), 0o600);

    // The copy is now its own installation: a plain rotation is not "cloned".
    let after = copy.run(&["rotate-installation-id", "--abandon-copied-ops"]);
    assert_eq!(after.code, 1, "{}", after.stderr);
    assert!(
        after.stderr.contains("rotate_refused_not_cloned"),
        "{}",
        after.stderr
    );
}

#[test]
fn register_and_verify_refuse_a_copied_state_directory() {
    let mut rig = Rig::new();
    rig.approved();
    let copy = copied_sandbox(&rig.sandbox);
    let original = std::mem::replace(&mut rig.sandbox, copy);
    let requests_before = rig.requests().len();

    for args in [vec!["verify", REG], vec!["test", REG], vec!["approve", REG]] {
        let out = rig.sandbox.run(&args);
        assert_eq!(out.code, 1, "{args:?}: {}", out.stderr);
        assert!(
            out.stderr.contains("error: installation_cloned:"),
            "{args:?}: {}",
            out.stderr
        );
    }
    let registered = rig.register_as("second", "other-pool");
    assert_eq!(registered.code, 1, "{}", registered.stderr);
    assert!(
        registered.stderr.contains("error: installation_cloned:"),
        "{}",
        registered.stderr
    );
    assert_eq!(
        rig.requests().len(),
        requests_before,
        "no describe or balance was sent from the copy"
    );

    // The original still works.
    let ok = original.run(&["verify", REG]);
    assert_eq!(ok.code, 0, "{}", ok.stderr);
}
