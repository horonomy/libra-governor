//! HORO-2570 P6: the daemon's enterprise admission, settlement and recovery
//! against a fictional stateful authority (`tests/fixtures/fake_authority.py`)
//! driven through the real corporate-budget client and approved identity.
//!
//! Everything is loopback-free and fictional: the authority is a local
//! script, not a service. The tests need `python3`; its absence is a
//! failure, not a skip. Time is the injected [`ManualClock`]; the only real
//! clock is the circuit breaker's monotonic `Instant`, which no test waits
//! out (a daemon restart builds a fresh client instead).

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use corporate_budget::identity;
use corporate_budget::registration::Registration;
use libra_governor_daemon::enterprise_binding::{binding_status, BindingStatus};
use libra_governor_daemon::enterprise_budget;
use libra_governor_daemon::shared_budget::{self, ManualClock, SharedBudgetRuntime};
use libra_governor_domain::{
    ChargeSource, ExecutorKind, PoolId, PrincipalId, QuotaUnit, ReservationState,
    SharedPoolReservationId, LOCAL_BUDGET_OWNER,
};
use libra_governor_ledger::{
    CapacitySource, EnterpriseOpState, EnterpriseReserveOutcome, ExecutorAttribution, LedgerStore,
    MeteredReserveRequest, SharedPoolReleaseOutcome, SharedPoolReserveRequest,
};
use libra_governor_protocol::{
    SharedBudgetCheckState, SharedBudgetDenyReason, SharedBudgetOutcome,
};
use serde_json::{json, Value};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

const START: &str = "2026-11-16T12:00:00Z";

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
    panic!("python3 is required by the enterprise admission tests and was not found")
}

/// One fictional authority: its state file is shared by every node.
struct Rig {
    _root: tempfile::TempDir,
    wrapper: PathBuf,
    state: PathBuf,
    control: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_authority.py");
        let wrapper = root.path().join("connector.sh");
        // -I -S: fast, isolated start-up (the call has a 1.5 s deadline).
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec \"{}\" -I -S \"{}\" \"$@\"\n",
                python(),
                script.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            state: root.path().join("authority.json"),
            control: root.path().join("control.json"),
            wrapper,
            _root: root,
        }
    }

    fn set_mode(&self, mode: &str) {
        fs::write(&self.control, json!({ "mode": mode }).to_string()).unwrap();
    }

    fn set_control(&self, control: Value) {
        fs::write(&self.control, control.to_string()).unwrap();
    }

    fn state(&self) -> Value {
        match fs::read_to_string(&self.state) {
            Ok(text) => serde_json::from_str(&text).unwrap(),
            Err(_) => json!({"holds": {}, "calls": {}, "fenced": [], "charges": {},
                              "limit": 50000, "spent_settled": 0}),
        }
    }

    fn calls(&self, op: &str) -> u64 {
        self.state()["calls"][op].as_u64().unwrap_or(0)
    }

    fn holds_in(&self, state: &str) -> Vec<Value> {
        self.state()["holds"]
            .as_object()
            .unwrap()
            .values()
            .filter(|h| h["state"] == state)
            .cloned()
            .collect()
    }

    fn total_calls(&self) -> u64 {
        self.state()["calls"]
            .as_object()
            .map_or(0, |calls| calls.values().filter_map(Value::as_u64).sum())
    }

    fn held(&self) -> i64 {
        self.holds_in("granted")
            .iter()
            .map(|h| h["amount"].as_i64().unwrap())
            .sum()
    }

    fn registration(&self, approved: bool) -> Registration {
        self.registration_version(approved, "1.2.0")
    }

    fn registration_version(&self, approved: bool, version: &str) -> Registration {
        let value = json!({
            "capability": "corporate_budget_authority",
            "contract_version": "libra.corporate-budget/0.1",
            "registration_id": "acme-ai-budget",
            "connector_id": "com.example.budget-connector",
            "connector_version": version,
            "enabled": true,
            "transport": {
                "kind": "oneshot_stdio",
                "executable": self.wrapper.to_str().unwrap(),
                "args": [self.state.to_str().unwrap(), self.control.to_str().unwrap()],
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
}

/// One installation: a state dir, a ledger, a runtime.
struct Node {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    rt: SharedBudgetRuntime,
    ledger: LedgerStore,
}

fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).unwrap()
}

impl Node {
    fn build(rig: &Rig, cap: u64, hold: u64, block: bool, approved: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let enterprise = if block {
            r#","enterprise":{"registration_id":"acme-ai-budget"}"#
        } else {
            ""
        };
        fs::write(
            dir.path().join("shared-budget.json"),
            format!(
                r#"{{"schema_version":1,"monthly_cap_usd_cents":{cap},"time_zone":"UTC","turn_hold_usd_cents":{hold}{enterprise}}}"#
            ),
        )
        .unwrap();
        if block {
            let registrations = dir.path().join("corporate-budget/registrations");
            fs::create_dir_all(&registrations).unwrap();
            fs::write(
                registrations.join("acme.json"),
                serde_json::to_string_pretty(&rig.registration(approved)).unwrap(),
            )
            .unwrap();
        }
        let clock = Arc::new(ManualClock::new(at(START)));
        let rt = SharedBudgetRuntime::load(dir.path()).with_clock(clock.clone());
        let ledger = LedgerStore::open(dir.path().join("ledger.sqlite3")).unwrap();
        Self {
            dir,
            clock,
            rt,
            ledger,
        }
    }

    fn new(rig: &Rig, cap: u64, hold: u64) -> Self {
        Self::build(rig, cap, hold, true, true)
    }

    /// A node over an existing state directory.
    fn over(dir: tempfile::TempDir, clock: Arc<ManualClock>) -> Self {
        let rt = SharedBudgetRuntime::load(dir.path()).with_clock(clock.clone());
        let ledger = LedgerStore::open(dir.path().join("ledger.sqlite3")).unwrap();
        Self {
            dir,
            clock,
            rt,
            ledger,
        }
    }

    /// `cp -R` of the whole state directory (the ledger with its -wal and
    /// -shm files), as an operator copying or restoring it would.
    fn cloned(&self) -> Node {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("/bin/cp")
            .arg("-R")
            .arg(self.dir.path().join("."))
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        Node::over(dir, Arc::new(ManualClock::new(self.rt.now())))
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("corporate-budget")
    }

    /// The identity and binding files, byte for byte.
    fn identity_files(&self) -> Vec<Option<Vec<u8>>> {
        ["installation_id", "lane_key", "installation_binding"]
            .iter()
            .map(|name| fs::read(self.home().join(name)).ok())
            .collect()
    }

    /// A daemon restart: fresh runtime (no breaker, leases or cache).
    fn restart(&mut self) {
        self.rt = SharedBudgetRuntime::load(self.dir.path()).with_clock(self.clock.clone());
    }

    fn write_config(&self, block: bool) {
        let enterprise = if block {
            r#","enterprise":{"registration_id":"acme-ai-budget"}"#
        } else {
            ""
        };
        fs::write(
            self.dir.path().join("shared-budget.json"),
            format!(
                r#"{{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC","turn_hold_usd_cents":1000{enterprise}}}"#
            ),
        )
        .unwrap();
    }

    fn charge_scan_enabled(&self, installation: &str) -> bool {
        let conn = rusqlite::Connection::open(self.dir.path().join("ledger.sqlite3")).unwrap();
        conn.query_row(
            "SELECT enabled FROM enterprise_charge_scan WHERE installation_id = ?1",
            [installation],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn startup(&mut self) -> Vec<String> {
        enterprise_budget::startup(&mut self.ledger, &self.rt)
    }

    fn installation_id(&self) -> String {
        fs::read_to_string(self.dir.path().join("corporate-budget/installation_id"))
            .unwrap()
            .trim()
            .to_string()
    }

    fn admit(&mut self, session: &str, prompt: Option<&str>) -> SharedBudgetOutcome {
        self.admit_for(session, prompt, None)
    }

    fn admit_for(
        &mut self,
        session: &str,
        prompt: Option<&str>,
        provider: Option<&str>,
    ) -> SharedBudgetOutcome {
        shared_budget::admit(&mut self.ledger, &self.rt, session, None, prompt, provider).unwrap()
    }

    fn reconcile(&mut self, calls: usize) -> enterprise_budget::ReconcileReport {
        enterprise_budget::reconcile(&mut self.ledger, &self.rt, calls).unwrap()
    }

    fn ops_in(&self, state: EnterpriseOpState) -> usize {
        self.ledger
            .enterprise_reserve_ops_in_state(&self.installation_id(), state)
            .unwrap()
            .len()
    }

    fn sql_count(&self, table: &str) -> i64 {
        let conn = rusqlite::Connection::open(self.dir.path().join("ledger.sqlite3")).unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }
}

struct Granted {
    id: SharedPoolReservationId,
    pool_id: String,
    hold: u64,
    reused: bool,
}

fn allowed(outcome: SharedBudgetOutcome) -> Granted {
    match outcome {
        SharedBudgetOutcome::Allowed {
            reservation_id,
            pool_id,
            hold_usd_cents,
            hold_reused,
            ..
        } => Granted {
            id: reservation_id,
            pool_id,
            hold: hold_usd_cents,
            reused: hold_reused,
        },
        other => panic!("expected Allowed, got {other:?}"),
    }
}

fn denied(outcome: SharedBudgetOutcome) -> (SharedBudgetDenyReason, Option<String>) {
    match outcome {
        SharedBudgetOutcome::Denied { reason, detail, .. } => (reason, detail),
        other => panic!("expected Denied, got {other:?}"),
    }
}

#[test]
fn a_new_hold_is_granted_by_the_authority_and_journalled_acked() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    assert_eq!((hold.hold, hold.reused), (1_000, false));
    assert_eq!(rig.held(), 1_000);
    assert_eq!(rig.calls("reserve"), 1);

    let installation = node.installation_id();
    let acked = node
        .ledger
        .enterprise_reserve_ops_in_state(&installation, EnterpriseOpState::Acked)
        .unwrap();
    assert_eq!(acked.len(), 1);
    assert_eq!(acked[0].reservation_id, Some(hold.id));
    assert!(acked[0].request_id.starts_with(&format!("{installation}:")));
}

#[test]
fn settled_and_released_holds_are_mirrored_exactly_once() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    let second = allowed(node.admit("s2", Some("p2")));
    let now = node.rt.now();
    node.ledger.settle_shared(first.id, Some(400), now).unwrap();
    node.ledger.release_shared(second.id, now).unwrap();

    let report = node.reconcile(8);
    assert_eq!((report.acked, report.rejected, report.failed), (2, 0, 0));
    let settled = rig.holds_in("settled");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0]["final"], 400);
    assert_eq!(rig.holds_in("released").len(), 1);
    assert_eq!(rig.state()["spent_settled"], 400);
    assert_eq!((rig.calls("settle"), rig.calls("release")), (1, 1));

    // Nothing is owed any more: a second pass sends nothing.
    assert_eq!(node.reconcile(8).calls, 0);
    assert_eq!((rig.calls("settle"), rig.calls("release")), (1, 1));
}

#[test]
fn a_post_hoc_charge_is_mirrored_once_under_its_own_id() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    shared_budget::charge(
        &mut node.ledger,
        &node.rt,
        "s2",
        None,
        250,
        "charge-key-1",
        ChargeSource::SubagentTranscript,
        None,
        None,
    )
    .unwrap();

    assert_eq!(node.reconcile(8).acked, 1);
    assert_eq!(rig.calls("charge"), 1);
    assert_eq!(rig.state()["spent_settled"], 250);
    assert_eq!(node.reconcile(8).calls, 0);
    assert_eq!(rig.calls("charge"), 1);
}

#[test]
fn concurrent_installations_never_over_reserve_one_500_dollar_pool() {
    let rig = Arc::new(Rig::new());
    // 8 installations each ask for a USD 100 hold against USD 500.
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let rig = rig.clone();
            std::thread::spawn(move || {
                let mut node = Node::new(&rig, 1_000_000, 10_000);
                node.admit(&format!("session-{i}"), Some("p1"))
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    let granted = outcomes
        .iter()
        .filter(|o| matches!(o, SharedBudgetOutcome::Allowed { .. }))
        .count();
    let insufficient = outcomes
        .iter()
        .filter(|o| {
            matches!(o, SharedBudgetOutcome::Denied { reason: SharedBudgetDenyReason::AuthorityDenied, detail: Some(d), .. } if d == "insufficient")
        })
        .count();
    assert_eq!((granted, insufficient), (5, 3), "{outcomes:?}");
    assert_eq!(rig.held(), 50_000);
    let state = rig.state();
    assert_eq!(state["calls"]["reserve"], 8);
    assert!(
        state["limit"].as_i64().unwrap() - state["spent_settled"].as_i64().unwrap() - rig.held()
            >= 0
    );
}

#[test]
fn the_installation_ceiling_denies_locally_without_asking_the_authority() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 1_500, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let (reason, detail) = denied(node.admit("s2", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::CapExhausted);
    assert_eq!(detail.as_deref(), Some("local_ceiling"));
    assert_eq!(rig.calls("reserve"), 1);
}

#[test]
fn an_unavailable_authority_fails_closed_and_the_circuit_denies_before_journalling() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s0", Some("p0")));
    rig.set_mode("unavailable");

    let (reason, detail) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(detail.as_deref(), Some("unavailable"));
    // The in-doubt reserve waits for recovery; its local hold is gone.
    assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 1);
    let pool = PoolId(first.pool_id);
    let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
    assert!(node
        .ledger
        .active_shared_hold_for_lane(
            &pool,
            &principal,
            "s1",
            None,
            ExecutorKind::AgentAbsent,
            node.rt.now()
        )
        .unwrap()
        .is_none());

    // Breaker open: the next prompt is denied with no call and no new op.
    rig.set_mode("ok");
    let calls_before = rig.calls("reserve");
    let (reason, detail) = denied(node.admit("s2", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(detail.as_deref(), Some("circuit_open"));
    assert_eq!(rig.calls("reserve"), calls_before);
    assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::Pending), 0);
}

#[test]
fn a_response_for_the_wrong_pool_is_not_trusted() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    rig.set_mode("wrong_pool");
    let (reason, detail) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(detail.as_deref(), Some("wrong_pool"));
    assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::Acked), 0);
}

/// Contract section 5, denial rows: the prompt is denied `authority_denied`,
/// the reserve is journalled `rejected` (final), nothing is held and the
/// circuit stays closed (the next prompt reaches the connector again).
#[test]
fn section_5_denials_reject_finally_hold_nothing_and_keep_the_circuit_closed() {
    for code in [
        "not_authorized",
        "pool_closed",
        "amount_too_large",
        "request_fenced",
    ] {
        let rig = Rig::new();
        let mut node = Node::new(&rig, 100_000, 1_000);
        rig.set_mode(&format!("deny:{code}"));
        let (reason, detail) = denied(node.admit("s1", Some("p1")));
        assert_eq!(reason, SharedBudgetDenyReason::AuthorityDenied, "{code}");
        assert!(
            detail.as_deref().is_some_and(|d| d.contains(code)),
            "{code}: {detail:?}"
        );
        assert_eq!(node.ops_in(EnterpriseOpState::Rejected), 1, "{code}");
        for other in [
            EnterpriseOpState::Pending,
            EnterpriseOpState::InDoubt,
            EnterpriseOpState::Acked,
        ] {
            assert_eq!(node.ops_in(other), 0, "{code}: {other:?}");
        }
        assert_eq!(rig.held(), 0, "{code}: nothing is held");
        let (reason, _) = denied(node.admit("s2", Some("p2")));
        assert_eq!(reason, SharedBudgetDenyReason::AuthorityDenied, "{code}");
        assert_eq!(
            rig.calls("reserve"),
            2,
            "{code}: the circuit stays closed, the second prompt reached the connector"
        );
    }
}

/// Contract section 5, error rows: the deny reason, the journal state and
/// whether the circuit opens (an open circuit denies the next prompt before
/// any connector call and before journalling).
#[test]
fn section_5_error_codes_deny_journal_and_trip_the_circuit_as_tabled() {
    let cases = [
        (
            "unauthenticated",
            SharedBudgetDenyReason::AuthorityUnavailable,
            EnterpriseOpState::InDoubt,
            true,
        ),
        (
            "not_authorized",
            SharedBudgetDenyReason::AuthorityDenied,
            EnterpriseOpState::Rejected,
            false,
        ),
        (
            "conflict",
            SharedBudgetDenyReason::AuthorityUnavailable,
            EnterpriseOpState::InDoubt,
            false,
        ),
        (
            "invalid",
            SharedBudgetDenyReason::AuthorityUnavailable,
            EnterpriseOpState::InDoubt,
            true,
        ),
        (
            "incompatible",
            SharedBudgetDenyReason::ConfigInvalid,
            EnterpriseOpState::InDoubt,
            true,
        ),
    ];
    for (code, want_reason, want_state, opens) in cases {
        let rig = Rig::new();
        let mut node = Node::new(&rig, 100_000, 1_000);
        rig.set_mode(&format!("error:{code}:never"));
        let (reason, _) = denied(node.admit("s1", Some("p1")));
        assert_eq!(reason, want_reason, "{code}");
        assert_eq!(node.ops_in(want_state), 1, "{code}: {want_state:?}");
        assert_eq!(node.ops_in(EnterpriseOpState::Acked), 0, "{code}");
        let (reason, _) = denied(node.admit("s2", Some("p2")));
        assert_ne!(reason, SharedBudgetDenyReason::CapExhausted, "{code}");
        assert_eq!(
            rig.calls("reserve"),
            if opens { 1 } else { 2 },
            "{code}: circuit {}",
            if opens { "opens" } else { "stays closed" }
        );
    }
}

/// Contract section 5 and R11(a): a connector that is slow, crashes, speaks
/// garbage, adds output after the frame, overruns the response cap or echoes
/// another request is never trusted. Every row denies `authority_unavailable`,
/// leaves the reserve `in_doubt` (never `acked`) and opens the circuit.
#[test]
fn transport_and_framing_faults_deny_journal_in_doubt_and_trip_the_circuit() {
    for mode in [
        "garbage",
        "trailing",
        "oversize",
        "echo_mismatch",
        "crash_before_apply",
        "slow",
    ] {
        let rig = Rig::new();
        let mut node = Node::new(&rig, 100_000, 1_000);
        if mode == "slow" {
            // Longer than the 1.5 s deadline the rig registers.
            rig.set_control(serde_json::json!({"mode": "ok", "delay_ms": 4000}));
        } else {
            rig.set_mode(mode);
        }
        let (reason, _) = denied(node.admit("s1", Some("p1")));
        assert_eq!(
            reason,
            SharedBudgetDenyReason::AuthorityUnavailable,
            "{mode}"
        );
        assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 1, "{mode}");
        assert_eq!(node.ops_in(EnterpriseOpState::Acked), 0, "{mode}");
        let (reason, detail) = denied(node.admit("s2", Some("p2")));
        assert_eq!(
            reason,
            SharedBudgetDenyReason::AuthorityUnavailable,
            "{mode}"
        );
        assert_eq!(detail.as_deref(), Some("circuit_open"), "{mode}");
        // A slow connector is killed before it records the call.
        let reached = u64::from(mode != "slow");
        assert_eq!(
            rig.calls("reserve"),
            reached,
            "{mode}: the open circuit spawns nothing"
        );
    }
}

/// Contract section 5, partial grant: a hold smaller than asked is not
/// trusted. The prompt is denied, the reserve is in doubt and recovery
/// (get, then release) frees the hold the authority applied.
#[test]
fn a_partial_grant_is_not_trusted_and_is_recovered_by_get_then_release() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    rig.set_mode("partial_grant");
    let (reason, _) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::Acked), 0);
    assert_eq!(rig.held(), 999, "the authority applied the smaller hold");

    // The circuit opened: the next prompt is denied before any connector call.
    let (reason, _) = denied(node.admit("s2", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(rig.calls("reserve"), 1);

    rig.set_mode("ok");
    node.restart();
    assert!(node.startup().is_empty());
    assert_eq!(rig.held(), 0);
    assert_eq!(node.ops_in(EnterpriseOpState::Resolved), 1);
    assert_eq!(
        (rig.calls("reserve"), rig.calls("get"), rig.calls("release")),
        (1, 1, 1)
    );
}

#[test]
fn a_lost_answer_is_recovered_by_get_then_release_exactly_once() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    rig.set_mode("apply_then_crash");
    let (reason, _) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    // The authority applied the reserve although Libra never saw the frame.
    assert_eq!(rig.held(), 1_000);

    rig.set_mode("ok");
    node.restart();
    assert!(node.startup().is_empty());
    assert_eq!(rig.held(), 0);
    assert_eq!(rig.holds_in("released").len(), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::Resolved), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::InDoubt), 0);
    // Never replayed: one reserve, one get, one release.
    assert_eq!(
        (rig.calls("reserve"), rig.calls("get"), rig.calls("release")),
        (1, 1, 1)
    );
    assert_eq!(node.reconcile(8).calls, 0);
}

#[test]
fn a_crash_between_the_journal_and_the_connector_call_recovers_exactly_once() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let seed = allowed(node.admit("s0", Some("p0")));
    let installation = node.installation_id();

    // Journal the intent exactly as Admit does, then "crash" before the
    // connector is ever called.
    let now = node.rt.now();
    let request_id = format!("{installation}:{}", uuid::Uuid::new_v4());
    let pool = PoolId(seed.pool_id);
    let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
    let outcome = node
        .ledger
        .reserve_shared_with_enterprise_op(
            MeteredReserveRequest {
                base: SharedPoolReserveRequest {
                    pool_id: &pool,
                    principal_id: &principal,
                    session_id: "crashy",
                    amount: 1_000,
                    unit: &QuotaUnit::UsdCents,
                    idempotency_key: "k-crash",
                    now,
                    ttl_secs: 3_600,
                    attribution: ExecutorAttribution::main_executor(Some(ChargeSource::TurnHold)),
                },
                session_cap: None,
                capacity_source: CapacitySource::LocalConfigured { cap: 100_000 },
            },
            None,
            &installation,
            &request_id,
        )
        .unwrap();
    let EnterpriseReserveOutcome::Granted { reservation, op } = outcome else {
        panic!("expected a journalled grant");
    };
    assert_eq!(op.state, EnterpriseOpState::Pending);

    node.restart();
    assert!(node.startup().is_empty());

    // Pending became in-doubt, the local hold is released, and the lookup
    // found nothing at the authority, which fences the id.
    let op = node.ledger.enterprise_op(&request_id).unwrap().unwrap();
    assert_eq!(op.state, EnterpriseOpState::Resolved);
    assert!(matches!(
        node.ledger.release_shared(reservation.id, now),
        Ok(SharedPoolReleaseOutcome::AlreadyFinal(_))
    ));
    assert!(rig.state()["fenced"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id == request_id.as_str()));
    assert_eq!(rig.calls("reserve"), 1, "only the seed reserve was sent");
    assert_eq!(rig.calls("get"), 1);
    assert_eq!(node.reconcile(8).calls, 0);
}

#[test]
fn a_connector_changed_after_approval_is_denied_by_admit_and_check_without_a_spawn() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    assert_eq!(rig.calls("reserve"), 1);
    let calls_before = (
        rig.calls("reserve"),
        rig.calls("balance"),
        rig.calls("get"),
        rig.calls("release"),
    );

    // The approved connector script changes on disk. The next decisions read
    // the digest (no spawn) and refuse, even ones that would have spawned
    // nothing: a reuse of the acked hold and a Check of its lane.
    let mut body = fs::read_to_string(&rig.wrapper).unwrap();
    body.push_str("# changed after approval\n");
    fs::write(&rig.wrapper, body).unwrap();

    let (reason, detail) = denied(node.admit("s1", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("approval_drift"));
    let (reason, detail) = denied(node.admit("s2", Some("p3")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("approval_drift"));

    let checked = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    let (reason, detail) = denied(checked);
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("approval_drift"));

    assert_eq!(
        (
            rig.calls("reserve"),
            rig.calls("balance"),
            rig.calls("get"),
            rig.calls("release")
        ),
        calls_before,
        "the connector was never run"
    );
}

/// The directory holding the rig's connector; its mode is what the trust
/// check reads.
fn set_rig_mode(rig: &Rig, mode: u32) {
    let root = rig.wrapper.parent().unwrap();
    fs::set_permissions(root, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_connector_directory_made_writable_after_approval_is_denied_by_admit_and_check_without_a_spawn()
{
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let calls_before = rig.total_calls();

    // Digests are unchanged; only the directory's mode moves. Decisions that
    // would spawn nothing (reuse of the acked hold, Check) still refuse.
    set_rig_mode(&rig, 0o777);
    let code = "connector_untrusted:world_writable";
    let (reason, detail) = denied(node.admit("s1", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some(code));
    let (reason, detail) = denied(node.admit("s2", Some("p3")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some(code));
    let checked = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    let (reason, detail) = denied(checked);
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some(code));
    assert_eq!(
        rig.total_calls(),
        calls_before,
        "the connector was never run"
    );

    set_rig_mode(&rig, 0o700);
    allowed(node.admit("s1", Some("p4")));
}

#[test]
fn reconcile_pauses_and_sends_nothing_while_the_connector_is_untrusted() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    node.ledger
        .settle_shared(hold.id, Some(400), node.rt.now())
        .unwrap();
    let calls_before = rig.total_calls();

    set_rig_mode(&rig, 0o777);
    let report = node.reconcile(8);
    assert_eq!(
        report.paused.as_deref(),
        Some("connector_untrusted:world_writable")
    );
    assert_eq!((report.acked, report.failed), (0, 0));
    assert_eq!(rig.total_calls(), calls_before, "nothing was sent");

    // The op was not failed or backed off: it goes out once trust returns.
    set_rig_mode(&rig, 0o700);
    assert_eq!(node.reconcile(8).acked, 1);
    assert_eq!(rig.calls("settle"), 1);
}

#[test]
fn status_reports_an_untrusted_connector_as_unusable() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    node.ledger
        .settle_shared(hold.id, Some(400), node.rt.now())
        .unwrap();
    let calls_before = rig.total_calls();

    set_rig_mode(&rig, 0o777);
    let snapshot = enterprise_budget::snapshot(&node.ledger, &node.rt)
        .unwrap()
        .unwrap();
    let status = enterprise_budget::status_view(&node.ledger, &node.rt)
        .unwrap()
        .unwrap();
    set_rig_mode(&rig, 0o700);

    assert_eq!(
        snapshot.connector_state,
        enterprise_budget::ConnectorState::Unusable(
            "connector_untrusted:world_writable".to_string()
        )
    );
    assert_eq!(status.connector_state, "unusable");
    assert_eq!(
        status.connector_detail.as_deref(),
        Some("connector_untrusted:world_writable")
    );
    // The owed counts stay visible, and nothing was spawned.
    assert_eq!(snapshot.mirror_backlog, 1);
    assert_eq!(snapshot.installation_id, Some(node.installation_id()));
    assert_eq!(rig.total_calls(), calls_before);
}

/// An original with one settled hold (a settle owed under its id) and one
/// live acked hold, and its copy.
fn original_and_clone(rig: &Rig) -> (Node, Node) {
    let mut original = Node::new(rig, 100_000, 1_000);
    let settled = allowed(original.admit("s1", Some("p1")));
    allowed(original.admit("s2", Some("p2")));
    let now = original.rt.now();
    original
        .ledger
        .settle_shared(settled.id, Some(400), now)
        .unwrap();
    let copy = original.cloned();
    (original, copy)
}

#[test]
fn a_cloned_state_directory_is_denied_and_sends_nothing_under_the_original_id() {
    let rig = Rig::new();
    let (mut original, mut copy) = original_and_clone(&rig);
    assert_eq!(binding_status(&original.home()), BindingStatus::Bound);
    assert_eq!(binding_status(&copy.home()), BindingStatus::Cloned);
    let calls_before = rig.total_calls();

    let (reason, detail) = denied(copy.admit("s3", Some("p3")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("installation_cloned"));
    let checked = shared_budget::check(&copy.ledger, &copy.rt, "s2", None, None).unwrap();
    let (reason, detail) = denied(checked);
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("installation_cloned"));
    let notes = copy.startup();
    assert!(
        notes.iter().any(|n| n.contains("installation_cloned")),
        "{notes:?}"
    );
    let report = copy.reconcile(8);
    assert_eq!(report.paused.as_deref(), Some("installation_cloned"));
    assert_eq!((report.calls, report.acked), (0, 0));
    let snapshot = enterprise_budget::snapshot(&copy.ledger, &copy.rt)
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.connector_state,
        enterprise_budget::ConnectorState::Unusable("installation_cloned".to_string())
    );
    assert_eq!(
        rig.total_calls(),
        calls_before,
        "the copy sent nothing under the original's id"
    );

    // The original still owns its ops and mirrors them.
    assert_eq!(original.reconcile(8).acked, 1);
    assert_eq!(rig.calls("settle"), 1);
}

#[test]
fn rotating_a_clone_without_confirmation_changes_nothing() {
    let rig = Rig::new();
    let (_original, mut copy) = original_and_clone(&rig);
    let files = copy.identity_files();
    let calls_before = rig.total_calls();

    for _ in 0..2 {
        let err = enterprise_budget::rotate_installation_id_with(&mut copy.ledger, &copy.rt, false)
            .unwrap_err();
        match err {
            enterprise_budget::RotateError::Cloned { owed } => {
                assert_eq!((owed.count, owed.amount), (1, 400));
            }
            other => panic!("expected Cloned, got {other:?}"),
        }
    }
    // The pre-existing entry point refuses a copy the same way.
    let err = enterprise_budget::rotate_installation_id(&mut copy.ledger, &copy.rt).unwrap_err();
    assert!(
        matches!(err, enterprise_budget::RotateError::Cloned { .. }),
        "{err:?}"
    );
    assert_eq!(copy.identity_files(), files);
    assert_eq!(rig.total_calls(), calls_before);
    assert_eq!(binding_status(&copy.home()), BindingStatus::Cloned);
}

#[test]
fn rotating_a_clone_abandons_copied_owed_ops_and_never_mirrors_them() {
    let rig = Rig::new();
    let (mut original, mut copy) = original_and_clone(&rig);
    let old_id = copy.installation_id();
    let old_lane_key = fs::read(copy.home().join("lane_key")).unwrap();
    let calls_before = rig.total_calls();

    let outcome =
        enterprise_budget::rotate_installation_id_with(&mut copy.ledger, &copy.rt, true).unwrap();
    assert_eq!(rig.total_calls(), calls_before, "no connector call at all");
    let abandoned = outcome
        .abandoned
        .expect("a clone rotation reports what it abandoned");
    assert_eq!((abandoned.count, abandoned.amount), (1, 400));
    assert_ne!(outcome.fresh, old_id);
    assert_eq!(copy.installation_id(), outcome.fresh);
    assert_ne!(
        fs::read(copy.home().join("lane_key")).unwrap(),
        old_lane_key
    );
    assert_eq!(binding_status(&copy.home()), BindingStatus::Bound);
    assert_eq!(copy.sql_count(
        "enterprise_budget_ops WHERE state = 'resolved' AND last_error_code = 'abandoned_clone'"
    ), 1);
    assert_eq!(copy.ops_in(EnterpriseOpState::Pending), 0);

    // The copy is its own installation now: its next admit goes out under the
    // new id, and the abandoned settle is never sent.
    copy.restart();
    allowed(copy.admit("s3", Some("p3")));
    let acked = copy
        .ledger
        .enterprise_reserve_ops_in_state(&outcome.fresh, EnterpriseOpState::Acked)
        .unwrap();
    assert_eq!(acked.len(), 1);
    assert_eq!(copy.reconcile(8).calls, 0);
    assert_eq!(rig.calls("settle"), 0);

    // The original's settle is applied exactly once.
    assert_eq!(original.reconcile(8).acked, 1);
    assert_eq!(rig.calls("settle"), 1);
    assert_eq!(rig.state()["spent_settled"], 400);
    assert_eq!(original.reconcile(8).calls, 0);
    assert_eq!(copy.reconcile(8).calls, 0);
    assert_eq!(rig.calls("settle"), 1);

    // Re-running converges: nothing left to abandon, and no longer a copy.
    let again = enterprise_budget::rotate_installation_id_with(&mut copy.ledger, &copy.rt, true)
        .unwrap_err();
    assert!(
        matches!(again, enterprise_budget::RotateError::NotCloned),
        "{again:?}"
    );
}

#[test]
fn the_abandon_flag_is_refused_on_the_original() {
    let rig = Rig::new();
    let (mut original, _copy) = original_and_clone(&rig);
    let files = original.identity_files();
    let err =
        enterprise_budget::rotate_installation_id_with(&mut original.ledger, &original.rt, true)
            .unwrap_err();
    assert!(
        matches!(err, enterprise_budget::RotateError::NotCloned),
        "{err:?}"
    );
    assert_eq!(original.identity_files(), files);
    assert_eq!(rig.calls("release"), 0);
}

#[test]
fn an_unbound_identity_is_bound_on_first_admit_and_check_never_writes() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let binding = node.home().join("installation_binding");

    // Nothing exists yet and a Check creates nothing.
    let checked = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    let (_, detail) = denied(checked);
    assert_eq!(detail.as_deref(), Some("installation_unregistered"));
    assert!(!binding.exists());

    allowed(node.admit("s1", Some("p1")));
    assert_eq!(binding_status(&node.home()), BindingStatus::Bound);
    assert_eq!(
        fs::metadata(&binding).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // A legacy id (no binding file) is bound by an Admit, never by a Check.
    fs::remove_file(&binding).unwrap();
    assert_eq!(binding_status(&node.home()), BindingStatus::Unbound);
    let checked = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    assert!(
        matches!(checked, SharedBudgetOutcome::Checked { .. }),
        "{checked:?}"
    );
    assert!(!binding.exists(), "Check must not write the binding");
    allowed(node.admit("s1", Some("p2")));
    assert_eq!(binding_status(&node.home()), BindingStatus::Bound);
}

#[test]
fn a_state_directory_moved_on_the_same_volume_is_not_a_clone() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let id = node.installation_id();
    let calls_before = rig.total_calls();

    // Move every entry into a new directory, as a rename of the state dir
    // would: same volume, same inode and birth time for corporate-budget/.
    let Node {
        dir,
        clock,
        rt,
        ledger,
    } = node;
    drop(rt);
    drop(ledger);
    let moved = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(dir.path()).unwrap() {
        let entry = entry.unwrap();
        fs::rename(entry.path(), moved.path().join(entry.file_name())).unwrap();
    }
    drop(dir);
    let mut node = Node::over(moved, clock);

    assert_eq!(binding_status(&node.home()), BindingStatus::Bound);
    assert_eq!(node.installation_id(), id);
    allowed(node.admit("s1", Some("p2")));
    assert!(rig.total_calls() >= calls_before);
}

#[test]
fn a_garbled_binding_is_refused() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let binding = node.home().join("installation_binding");
    let calls_before = rig.total_calls();

    for text in [
        "garbage",
        "",
        "v1 ino=abc btime=none\n",
        "v2 ino=1 btime=none\n",
    ] {
        fs::write(&binding, text).unwrap();
        assert_eq!(
            binding_status(&node.home()),
            BindingStatus::Invalid,
            "{text:?}"
        );
        let (reason, detail) = denied(node.admit("s2", Some("p2")));
        assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
        assert_eq!(detail.as_deref(), Some("installation_binding_invalid"));
        let checked = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
        let (_, detail) = denied(checked);
        assert_eq!(detail.as_deref(), Some("installation_binding_invalid"));
        assert_eq!(
            node.reconcile(8).paused.as_deref(),
            Some("installation_binding_invalid")
        );
    }
    assert_eq!(rig.total_calls(), calls_before);

    // A birth time recorded as `none` is not compared; a wrong inode is a copy.
    let ino = fs::metadata(node.home()).unwrap().ino();
    fs::write(&binding, format!("v1 ino={ino} btime=none\n")).unwrap();
    assert_eq!(binding_status(&node.home()), BindingStatus::Bound);
    fs::write(&binding, format!("v1 ino={} btime=none\n", ino + 1)).unwrap();
    assert_eq!(binding_status(&node.home()), BindingStatus::Cloned);
    // A recorded birth time that does not match is a copy too.
    fs::write(&binding, format!("v1 ino={ino} btime=1\n")).unwrap();
    assert_eq!(binding_status(&node.home()), BindingStatus::Cloned);
}

/// Matrix row 7b through the daemon: the mirror of a superseded expired hold
/// is `seq 1` (`local_expiry`), and a late real settle of the same hold is
/// sent as `seq 2`, which the authority applies as an amend.
#[test]
fn a_late_settle_after_a_mirrored_local_expiry_is_sent_as_seq_2_and_amends() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    assert_eq!(hold.hold, 1_000);

    // The lease passes with no Stop: the sweep expires the hold, and nothing
    // is sent for it while no later record carries it.
    node.clock.set(at("2026-11-16T14:30:00Z"));
    enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8).unwrap();
    assert_eq!(rig.calls("settle"), 0);

    // A later main-lane record (agent_id None, a turn-hold charge) supersedes
    // it: its own mirror goes first, then the expiry's.
    shared_budget::charge(
        &mut node.ledger,
        &node.rt,
        "s1",
        None,
        50,
        "charge-key-7b",
        ChargeSource::TurnHold,
        None,
        None,
    )
    .unwrap();
    node.reconcile(8);
    node.reconcile(8);
    let settles = |rig: &Rig| -> Vec<Value> {
        rig.state()["holds"]
            .as_object()
            .unwrap()
            .values()
            .find(|h| h.get("settles").is_some())
            .map(|h| h["settles"].as_array().unwrap().clone())
            .unwrap_or_default()
    };
    let first = settles(&rig);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["seq"], 1);
    assert_eq!(first[0]["basis"], "local_expiry");
    assert_eq!(first[0]["actual"], 0);

    // The Stop for the expired turn arrives late.
    let settlement =
        shared_budget::settle_turn(&mut node.ledger, &node.rt, "s1", None, Some("p1")).unwrap();
    let via_hook = matches!(settlement, shared_budget::TurnSettlement::Settled { .. });
    if !via_hook {
        // The Stop hook treats this as a replay; settle through the ledger
        // seam the hook would have used.
        node.ledger
            .settle_shared(hold.id, Some(1_000), node.rt.now())
            .unwrap();
    }
    eprintln!(
        "row 7b: late settle via {}",
        if via_hook {
            "settle_turn (hook path)"
        } else {
            "ledger.settle_shared (seam)"
        }
    );
    node.reconcile(8);
    node.reconcile(8);

    let all = settles(&rig);
    assert_eq!(all.len(), 2, "{all:?}");
    assert_eq!(all[1]["seq"], 2);
    assert_ne!(
        all[1]["basis"], "local_expiry",
        "a real settle carries the pricing basis, not the expiry basis"
    );
    assert!(all[1]["basis"].is_string(), "{all:?}");
    assert_eq!(all[1]["actual"], 1_000);
    let amended = rig.state()["holds"]
        .as_object()
        .unwrap()
        .values()
        .find(|h| h.get("settles").is_some())
        .cloned()
        .unwrap();
    assert_eq!(amended["final"], 1_000, "the authority amended the hold");
    assert_eq!(rig.calls("settle"), 2);
    assert_eq!(
        node.sql_count("enterprise_budget_ops WHERE op = 'settle' AND seq = 2 AND state = 'acked'"),
        1
    );
    // Nothing is owed any more.
    assert_eq!(node.reconcile(8).calls, 0);
}

#[test]
fn check_admits_only_a_lane_the_authority_acknowledged() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let before = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    assert!(
        matches!(before, SharedBudgetOutcome::Denied { .. }),
        "{before:?}"
    );

    allowed(node.admit("s1", Some("p1")));
    let after = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    assert!(matches!(
        after,
        SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Admitted,
            ..
        }
    ));
    // A lane with no hold is never admitted locally, even with a healthy
    // authority and plenty of cap.
    let other = shared_budget::check(&node.ledger, &node.rt, "s2", None, None).unwrap();
    let (reason, detail) = denied(other);
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(detail.as_deref(), Some("no_acked_hold"));
}

#[test]
fn a_new_turn_reuses_an_acked_hold_and_a_restart_expires_it_never_releases_it() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    let second = allowed(node.admit("s1", Some("p2")));
    assert!(second.reused);
    assert_eq!(second.id, first.id);
    assert_eq!((rig.calls("reserve"), rig.calls("balance")), (1, 0));

    // A restart counts the lease as elapsed: the next new turn takes the
    // fresh-reserve path with a new id.
    node.restart();
    node.clock.set(at("2026-11-16T12:00:10Z"));
    let third = allowed(node.admit("s1", Some("p3")));
    assert!(!third.reused);
    assert_ne!(third.id, first.id);
    assert_eq!(rig.calls("reserve"), 2);

    // The old hold carried p1 and p2: it is expired, not released, and its
    // prompt rows survive for a late Stop.
    let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
    let old = node
        .ledger
        .get_shared_reservation(first.id)
        .unwrap()
        .unwrap();
    assert_eq!(old.state, ReservationState::Expired);
    assert_eq!(
        node.ledger
            .prompts_for_hold(&principal, "s1", first.id)
            .unwrap(),
        vec!["p1".to_string(), "p2".to_string()]
    );
    assert_eq!(
        node.ledger.hold_for_prompt(&principal, "s1", "p3").unwrap(),
        Some(third.id)
    );

    // Nothing refunds it: no release, the authority still holds both, and
    // the expiry is reported as an orphan until a later record carries it.
    assert_eq!(node.reconcile(8).calls, 0);
    assert_eq!(rig.calls("release"), 0);
    assert_eq!(rig.holds_in("granted").len(), 2);
    let snapshot = enterprise_budget::snapshot(&node.ledger, &node.rt)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            snapshot.orphan_expiries.count,
            snapshot.orphan_expiries.amount
        ),
        (1, 1_000)
    );
}

#[test]
fn a_superseded_expiry_is_mirrored_as_a_local_expiry_settle_never_a_release() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    node.restart();
    node.clock.set(at("2026-11-16T12:00:10Z"));
    let third = allowed(node.admit("s1", Some("p3")));
    node.clock.set(at("2026-11-16T12:00:20Z"));
    node.ledger
        .settle_shared(third.id, Some(900), node.rt.now())
        .unwrap();

    // The carrier's settle goes first; only then is the old hold superseded.
    assert_eq!(node.reconcile(8).acked, 1);
    assert_eq!(node.reconcile(8).acked, 1);
    let mut finals: Vec<i64> = rig
        .holds_in("settled")
        .iter()
        .map(|h| h["final"].as_i64().unwrap())
        .collect();
    finals.sort_unstable();
    assert_eq!(finals, vec![0, 900]);
    assert_eq!(rig.state()["spent_settled"], 900);
    assert_eq!(rig.calls("release"), 0);
    // Contract sections 3 and 9: the expiry carries seq 1, actual 0, the
    // reserved basis `local_expiry` and `usage_known=false`.
    let expiry = rig
        .holds_in("settled")
        .into_iter()
        .find(|h| h["final"] == 0)
        .expect("the expired hold was settled at zero");
    let sent = expiry["settles"]
        .as_array()
        .expect("the fake records settles");
    assert_eq!(sent.len(), 1, "{expiry}");
    assert_eq!(sent[0]["seq"], 1, "{expiry}");
    assert_eq!(sent[0]["basis"], "local_expiry", "{expiry}");
    assert_eq!(sent[0]["usage_known"], false, "{expiry}");
    assert_eq!(
        node.ledger
            .get_shared_reservation(first.id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Expired
    );
    assert_eq!(node.reconcile(8).calls, 0);
}

#[test]
fn a_lease_that_elapses_in_a_running_daemon_expires_the_hold_never_releases_it() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    allowed(node.admit("s1", Some("p2")));
    assert_eq!(rig.calls("reserve"), 1);

    node.rt.enterprise().age_leases(Duration::from_secs(7_201));
    let third = allowed(node.admit("s1", Some("p3")));
    assert!(!third.reused);
    assert_eq!(rig.calls("reserve"), 2);
    assert_eq!(
        node.ledger
            .get_shared_reservation(first.id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Expired
    );
    node.reconcile(8);
    assert_eq!(rig.calls("release"), 0);
}

#[test]
fn an_open_circuit_leaves_the_old_hold_in_service() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    rig.set_mode("unavailable");
    // A different lane fails and opens the breaker.
    denied(node.admit("s2", Some("p2")));
    // Lease elapsed for s1, but the circuit is open: s1's new prompt is
    // denied while its old hold stays live and acked for in-flight tool calls.
    node.rt.enterprise().age_leases(Duration::from_secs(7_201));
    let (reason, detail) = denied(node.admit("s1", Some("p3")));
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
    assert_eq!(detail.as_deref(), Some("circuit_open"));
    assert_eq!(
        node.ledger
            .get_shared_reservation(first.id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Active
    );
    let check = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    assert!(matches!(
        check,
        SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Admitted,
            ..
        }
    ));
}

#[test]
fn a_changed_registration_starts_from_a_fresh_client() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s0", Some("p0")));
    rig.set_mode("unavailable");
    denied(node.admit("s1", Some("p1")));
    let before = enterprise_budget::snapshot(&node.ledger, &node.rt)
        .unwrap()
        .unwrap();
    assert!(before.breaker_open && before.balance.is_some());

    // The operator re-registers the connector at a new version.
    fs::write(
        node.dir
            .path()
            .join("corporate-budget/registrations/acme.json"),
        serde_json::to_string_pretty(&rig.registration_version(true, "1.2.1")).unwrap(),
    )
    .unwrap();
    let after = enterprise_budget::snapshot(&node.ledger, &node.rt)
        .unwrap()
        .unwrap();
    assert!(!after.breaker_open);
    assert_eq!(after.consecutive_failures, 0);
    assert!(after.balance.is_none());

    rig.set_mode("ok");
    allowed(node.admit("s2", Some("p2")));
}

#[test]
fn identity_files_are_private_and_a_readable_lane_key_is_refused() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let home = node.dir.path().join("corporate-budget");
    for name in ["installation_id", "lane_key"] {
        let mode = fs::metadata(home.join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{name}");
    }
    // No temp file is left behind by the atomic publish.
    let mut names: Vec<String> = fs::read_dir(&home)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "installation_binding",
            "installation_id",
            "lane_key",
            "registrations"
        ]
    );
    let binding_mode = fs::metadata(home.join("installation_binding"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(binding_mode, 0o600);

    fs::set_permissions(home.join("lane_key"), fs::Permissions::from_mode(0o640)).unwrap();
    let (reason, detail) = denied(node.admit("s2", Some("p2")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("lane_key_permissions"));
}

#[test]
fn a_lapsed_hold_is_released_by_recovery() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    rig.set_mode("apply_then_crash");
    denied(node.admit("s1", Some("p1")));
    rig.set_control(json!({"mode": "ok", "lapse": true}));
    node.restart();
    assert!(node.startup().is_empty());
    assert_eq!(rig.holds_in("released").len(), 1);
    assert_eq!(node.ops_in(EnterpriseOpState::Resolved), 1);
    assert_eq!((rig.calls("get"), rig.calls("release")), (1, 1));
}

#[test]
fn recovery_resumes_at_release_when_a_one_call_pass_ran_out_of_budget() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    rig.set_mode("apply_then_crash");
    denied(node.admit("s1", Some("p1")));
    rig.set_mode("ok");
    node.restart();

    // One call: `get` sees the hold granted; the budget is spent, so the
    // op remembers it is owed a release.
    let first = node.reconcile(1);
    assert_eq!(first.calls, 1);
    let owed = node
        .ledger
        .enterprise_reserve_ops_in_state(&node.installation_id(), EnterpriseOpState::InDoubt)
        .unwrap();
    assert_eq!(owed[0].last_error_code.as_deref(), Some("release_pending"));
    assert_eq!((rig.calls("get"), rig.calls("release")), (1, 0));
    // Backing off: nothing is due at the same instant.
    assert_eq!(node.reconcile(1).calls, 0);

    // Later one call is enough: release directly, no second `get`.
    node.clock.set(at("2026-11-16T12:00:10Z"));
    let resumed = node.reconcile(1);
    assert_eq!((resumed.calls, resumed.resolved), (1, 1));
    assert_eq!((rig.calls("get"), rig.calls("release")), (1, 1));
    assert_eq!(rig.held(), 0);
}

#[test]
fn an_unapproved_registration_denies_config_invalid_without_a_connector_call() {
    let rig = Rig::new();
    let mut node = Node::build(&rig, 100_000, 1_000, true, false);
    let (reason, detail) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("registration_unapproved"));
    assert_eq!(rig.calls("reserve"), 0);
}

#[test]
fn rotating_the_installation_id_drains_what_is_owed_first() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    let old = node.installation_id();
    let now = node.rt.now();
    node.ledger.settle_shared(hold.id, Some(300), now).unwrap();

    let fresh = enterprise_budget::rotate_installation_id(&mut node.ledger, &node.rt).unwrap();
    assert_ne!(fresh, old);
    assert_eq!(node.installation_id(), fresh);
    assert_eq!(rig.holds_in("settled")[0]["final"], 300);
    assert!(node
        .ledger
        .enterprise_mirror_backlog(&old, now + time::Duration::days(1), 10)
        .unwrap()
        .is_empty());

    // The next hold is journalled under the new id.
    allowed(node.admit("s2", Some("p2")));
    let acked = node
        .ledger
        .enterprise_reserve_ops_in_state(&fresh, EnterpriseOpState::Acked)
        .unwrap();
    assert_eq!(acked.len(), 1);
}

#[test]
fn a_codex_lane_stays_local_and_never_reaches_the_authority() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    // Not enrolled: inert, exactly as without the block.
    assert_eq!(
        node.admit_for("c1", Some("t1"), Some("codex")),
        SharedBudgetOutcome::NotConfigured
    );
    // Enrolled: the local hold is granted and the authority is not asked.
    fs::write(node.dir.path().join("shared-budget.codex"), "").unwrap();
    allowed(node.admit_for("c2", Some("t2"), Some("codex")));
    assert_eq!(rig.calls("reserve"), 0);
    assert!(!node
        .dir
        .path()
        .join("corporate-budget/installation_id")
        .exists());
    assert_eq!(node.sql_count("enterprise_budget_ops"), 0);
}

#[test]
fn without_the_block_the_local_path_is_untouched() {
    let rig = Rig::new();
    let mut node = Node::build(&rig, 100_000, 1_000, false, true);
    assert!(node.startup().is_empty());
    let hold = allowed(node.admit("s1", Some("p1")));
    assert_eq!(hold.hold, 1_000);
    let check = shared_budget::check(&node.ledger, &node.rt, "s1", None, None).unwrap();
    assert!(matches!(
        check,
        SharedBudgetOutcome::Checked {
            state: SharedBudgetCheckState::Admitted,
            ..
        }
    ));
    let now = node.rt.now();
    node.ledger.settle_shared(hold.id, Some(100), now).unwrap();
    assert_eq!(
        node.reconcile(8),
        enterprise_budget::ReconcileReport::default()
    );

    // No connector call, no identity, no registration directory, no rows.
    assert_eq!(rig.calls("reserve") + rig.calls("settle"), 0);
    assert!(!node.dir.path().join("corporate-budget").exists());
    assert_eq!(node.sql_count("enterprise_budget_ops"), 0);
    assert_eq!(node.sql_count("enterprise_charge_scan"), 0);
    assert!(enterprise_budget::snapshot(&node.ledger, &node.rt)
        .unwrap()
        .is_none());
}

#[test]
fn removing_the_block_switches_the_ledger_mode_off_at_the_next_start() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let installation = node.installation_id();
    let enabled = |node: &Node| -> bool {
        let conn = rusqlite::Connection::open(node.dir.path().join("ledger.sqlite3")).unwrap();
        conn.query_row(
            "SELECT enabled FROM enterprise_charge_scan WHERE installation_id = ?1",
            [&installation],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(enabled(&node));

    fs::write(
        node.dir.path().join("shared-budget.json"),
        r#"{"schema_version":1,"monthly_cap_usd_cents":100000,"time_zone":"UTC"}"#,
    )
    .unwrap();
    node.restart();
    assert!(node.startup().is_empty());
    assert!(!enabled(&node));
}

#[test]
fn rotation_recovers_a_reserve_left_pending_by_a_crash_instead_of_orphaning_it() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let seed = allowed(node.admit("s0", Some("p0")));
    let old = node.installation_id();

    // A crash between the journal and the connector call leaves the reserve
    // `pending`; rotation runs with the daemon down, so only rotation can
    // recover it.
    let now = node.rt.now();
    let request_id = format!("{old}:{}", uuid::Uuid::new_v4());
    let pool = PoolId(seed.pool_id);
    let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
    let outcome = node
        .ledger
        .reserve_shared_with_enterprise_op(
            MeteredReserveRequest {
                base: SharedPoolReserveRequest {
                    pool_id: &pool,
                    principal_id: &principal,
                    session_id: "crashy",
                    amount: 1_000,
                    unit: &QuotaUnit::UsdCents,
                    idempotency_key: "k-rotate-crash",
                    now,
                    ttl_secs: 3_600,
                    attribution: ExecutorAttribution::main_executor(Some(ChargeSource::TurnHold)),
                },
                session_cap: None,
                capacity_source: CapacitySource::LocalConfigured { cap: 100_000 },
            },
            None,
            &old,
            &request_id,
        )
        .unwrap();
    let EnterpriseReserveOutcome::Granted { op, .. } = outcome else {
        panic!("expected a journalled grant");
    };
    assert_eq!(op.state, EnterpriseOpState::Pending);
    // The seed hold is still active under the old id, so settle it first: the
    // rotation refusal for an active hold is covered by its own test.
    node.ledger
        .settle_shared(seed.id, Some(300), node.rt.now())
        .unwrap();

    let fresh = enterprise_budget::rotate_installation_id(&mut node.ledger, &node.rt).unwrap();
    assert_ne!(fresh, old);
    // The pending reserve was resolved with a lookup (the authority never saw
    // it, which fences the id), not left under the old installation id.
    let op = node.ledger.enterprise_op(&request_id).unwrap().unwrap();
    assert_eq!(op.state, EnterpriseOpState::Resolved);
    assert_eq!(rig.calls("get"), 1);
    assert!(rig.state()["fenced"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id == request_id.as_str()));
    assert!(node
        .ledger
        .enterprise_reserve_ops_in_state(&old, EnterpriseOpState::Pending)
        .unwrap()
        .is_empty());
}

#[test]
fn rotation_refuses_while_a_hold_is_active_under_the_old_id() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let old = node.installation_id();
    let err = enterprise_budget::rotate_installation_id(&mut node.ledger, &node.rt).unwrap_err();
    assert!(
        matches!(err, enterprise_budget::RotateError::Undrained(_)),
        "{err:?}"
    );
    assert_eq!(node.installation_id(), old);
}

#[test]
fn rotation_refuses_while_an_expiry_is_unsettled_under_the_old_id() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let old = node.installation_id();
    // The hold's TTL passes with no Stop: it expires unsettled (an orphan).
    node.clock.set(at("2026-11-16T14:30:00Z"));
    node.ledger
        .expire_stale_shared_pool_reservations(node.rt.now())
        .unwrap();
    let err = enterprise_budget::rotate_installation_id(&mut node.ledger, &node.rt).unwrap_err();
    assert!(
        matches!(err, enterprise_budget::RotateError::Undrained(_)),
        "{err:?}"
    );
    assert_eq!(node.installation_id(), old);
}

#[test]
fn removing_the_block_live_switches_the_mode_off_and_tags_the_charges() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    allowed(node.admit("s1", Some("p1")));
    let installation = node.installation_id();
    shared_budget::charge(
        &mut node.ledger,
        &node.rt,
        "s2",
        None,
        250,
        "charge-key-live",
        ChargeSource::SubagentTranscript,
        None,
        None,
    )
    .unwrap();
    assert!(node.charge_scan_enabled(&installation));

    // No restart: the next request after the removal does the final tag.
    node.write_config(false);
    allowed(node.admit("s3", Some("p3")));
    assert!(!node.charge_scan_enabled(&installation));
    let conn = rusqlite::Connection::open(node.dir.path().join("ledger.sqlite3")).unwrap();
    let charge_ops: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM enterprise_budget_ops WHERE op = 'charge'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(charge_ops, 1);

    // Putting the block back records the mode again.
    node.write_config(true);
    allowed(node.admit("s4", Some("p4")));
    assert!(node.charge_scan_enabled(&installation));
}

// ---- P7: the reconcile pass, the periodic tick and the Reconcile request ----

#[test]
fn a_pass_without_an_enterprise_block_does_nothing_and_spawns_nothing() {
    let rig = Rig::new();
    let mut node = Node::build(&rig, 100_000, 1_000, false, false);
    let pass = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8).unwrap();
    assert_eq!(pass, None);
    assert_eq!(rig.total_calls(), 0);
}

#[test]
fn a_pass_with_an_open_breaker_spawns_nothing_and_reports_what_is_owed() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s0", Some("p0")));
    rig.set_mode("unavailable");
    denied(node.admit("s1", Some("p1")));
    node.ledger
        .settle_shared(first.id, Some(900), node.rt.now())
        .unwrap();
    let before = rig.total_calls();

    let pass = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8)
        .unwrap()
        .unwrap();
    assert_eq!(pass.report.calls, 0);
    assert_eq!(pass.report.paused.as_deref(), Some("circuit_open"));
    assert_eq!((pass.in_doubt, pass.backlog), (1, 1));
    assert!(pass.breaker_open);
    assert_eq!(rig.total_calls(), before);
}

#[test]
fn a_pass_drains_up_to_its_call_budget_and_reports_the_rest_as_owed() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    for (session, prompt) in [("s1", "p1"), ("s2", "p2"), ("s3", "p3")] {
        let hold = allowed(node.admit(session, Some(prompt)));
        node.ledger
            .settle_shared(hold.id, Some(100), node.rt.now())
            .unwrap();
    }
    let first = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 2)
        .unwrap()
        .unwrap();
    assert_eq!(
        (first.report.calls, first.report.acked, first.backlog),
        (2, 2, 1)
    );
    let second = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 2)
        .unwrap()
        .unwrap();
    assert_eq!((second.report.acked, second.backlog), (1, 0));
    assert_eq!(rig.holds_in("settled").len(), 3);
}

#[test]
fn the_lease_map_shrinks_when_the_hold_is_final() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let hold = allowed(node.admit("s1", Some("p1")));
    assert_eq!(node.rt.enterprise().lease_count(), 1);

    enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8).unwrap();
    assert_eq!(node.rt.enterprise().lease_count(), 1, "the hold is live");

    node.ledger
        .settle_shared(hold.id, Some(900), node.rt.now())
        .unwrap();
    enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8).unwrap();
    assert_eq!(node.rt.enterprise().lease_count(), 0);
}

#[test]
fn a_lapsed_hold_is_carried_by_expiry_with_no_traffic_never_released() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let first = allowed(node.admit("s1", Some("p1")));
    node.rt.enterprise().age_leases(Duration::from_secs(7_201));
    node.clock.set(at("2026-11-16T14:30:00Z"));

    // The pass alone sweeps the hold: expired locally, nothing sent, the
    // authority keeps its provisional charge, and the lease is forgotten.
    let pass = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8)
        .unwrap()
        .unwrap();
    assert_eq!(pass.report.calls, 0);
    assert_eq!(
        node.ledger
            .get_shared_reservation(first.id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Expired
    );
    assert_eq!(node.rt.enterprise().lease_count(), 0);
    assert_eq!(
        (rig.calls("release"), rig.holds_in("granted").len()),
        (0, 1)
    );
    assert_eq!(
        enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8)
            .unwrap()
            .unwrap()
            .report
            .calls,
        0,
        "an orphan expiry is not mirrored twice"
    );

    // A later settle in the lane carries the spend; the expiry is then
    // mirrored once as a zero local-expiry settle, so nothing counts twice.
    let second = allowed(node.admit("s1", Some("p2")));
    node.ledger
        .settle_shared(second.id, Some(900), node.rt.now())
        .unwrap();
    for _ in 0..3 {
        enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8).unwrap();
    }
    let mut finals: Vec<i64> = rig
        .holds_in("settled")
        .iter()
        .map(|h| h["final"].as_i64().unwrap())
        .collect();
    finals.sort_unstable();
    assert_eq!(finals, vec![0, 900]);
    assert_eq!(rig.state()["spent_settled"], 900);
    assert_eq!(rig.calls("release"), 0);
}

fn fast_tick() -> libra_governor_daemon::enterprise_tick::TickConfig {
    libra_governor_daemon::enterprise_tick::TickConfig {
        interval: Duration::from_millis(50),
        max_backoff: Duration::from_millis(400),
        max_calls: 2,
        wall_budget: Duration::from_secs(3),
    }
}

/// A running `serve` over a node's state directory. `rt` is the runtime the
/// daemon uses, so a test can drive admission through the same breaker.
struct Serving {
    rt: Arc<SharedBudgetRuntime>,
    socket: PathBuf,
    log: PathBuf,
    thread: std::thread::JoinHandle<()>,
}

impl Serving {
    fn start(node: &Node, tick: libra_governor_daemon::enterprise_tick::TickConfig) -> Self {
        let dir = node.dir.path();
        let rt = Arc::new(SharedBudgetRuntime::load(dir).with_clock(node.clock.clone()));
        let config = libra_governor_daemon::DaemonConfig {
            socket_path: dir.join("d.sock"),
            ledger_path: dir.join("ledger.sqlite3"),
            log_path: dir.join("daemon.log"),
            recon_budget: libra_governor_daemon::recon::ReconBudget::default(),
            replan_hysteresis: libra_governor_domain::ReplanHysteresisConfig::default(),
            policy: libra_governor_daemon::default_admission_policy(),
            lifetime_scope: libra_governor_domain::LifetimeScope::LifetimeBounded,
            reservation_ttl_secs: 900,
            gateway: None,
            gateway_stats: Arc::new(Default::default()),
            gateway_session_header: libra_governor_gateway::proxy::DEFAULT_SESSION_HEADER
                .to_string(),
            extensions: None,
            extension_runtime: std::sync::OnceLock::new(),
            outcome_authority: None,
            progressive_interval_secs: libra_governor_daemon::DEFAULT_PROGRESSIVE_INTERVAL_SECS,
            launch_gate: None,
            shared_budget: rt.clone(),
        };
        let listener = UnixListener::bind(&config.socket_path).unwrap();
        let (socket, log) = (config.socket_path.clone(), config.log_path.clone());
        let thread = std::thread::spawn(move || {
            libra_governor_daemon::serve_with_tick(listener, &config, tick).unwrap();
        });
        let serving = Self {
            rt,
            socket,
            log,
            thread,
        };
        // The socket accepts connections before `serve` has run its start-up
        // recovery and drain. A reply means the accept loop is running; without
        // it that drain can mirror, or release, work the test is creating.
        serving.roundtrip(
            libra_governor_protocol::PROTOCOL_VERSION,
            libra_governor_protocol::Request::Status,
        );
        serving
    }

    fn roundtrip(&self, protocol_version: u32, request: libra_governor_protocol::Request) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        let envelope = libra_governor_protocol::RequestEnvelope {
            protocol_version,
            request,
        };
        libra_governor_protocol::wire::write_message(&stream, &envelope).unwrap();
        let _: libra_governor_protocol::ResponseEnvelope =
            libra_governor_protocol::wire::read_message(std::io::BufReader::new(&stream)).unwrap();
    }

    fn reconcile(
        &self,
        max_calls: Option<u32>,
        wall_ms: Option<u64>,
    ) -> libra_governor_protocol::EnterpriseReconcileReport {
        use libra_governor_protocol::{Request, SharedBudgetOutcome, SharedBudgetRequest};
        let stream = UnixStream::connect(&self.socket).unwrap();
        let envelope = libra_governor_protocol::RequestEnvelope {
            protocol_version: libra_governor_protocol::PROTOCOL_VERSION,
            request: Request::SharedBudget {
                shared_budget: SharedBudgetRequest::Reconcile { max_calls, wall_ms },
            },
        };
        libra_governor_protocol::wire::write_message(&stream, &envelope).unwrap();
        let reply: libra_governor_protocol::ResponseEnvelope =
            libra_governor_protocol::wire::read_message(std::io::BufReader::new(&stream)).unwrap();
        let libra_governor_protocol::Response::SharedBudget(outcome) = reply.response else {
            panic!("expected a shared budget response");
        };
        let SharedBudgetOutcome::Reconciled(report) = *outcome else {
            panic!("expected a reconcile report");
        };
        *report
    }

    /// The pre-jitter waits the tick logged after each pass that found the
    /// breaker open, in order.
    fn open_breaker_waits(&self) -> Vec<u64> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("enterprise reconcile tick") && l.contains("circuit_open"))
            .filter_map(|l| {
                l.rsplit("next wait ")
                    .next()?
                    .strip_suffix(" ms")?
                    .parse()
                    .ok()
            })
            .collect()
    }

    /// A client speaking a newer protocol makes `serve` return, which drops
    /// the tick's shutdown channel.
    fn stop(self) {
        self.roundtrip(
            libra_governor_protocol::PROTOCOL_VERSION + 1,
            libra_governor_protocol::Request::Status,
        );
        self.thread.join().unwrap();
    }
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_tick_drains_the_backlog_with_no_request_traffic() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let serving = Serving::start(&node, fast_tick());
    let hold = allowed(
        shared_budget::admit(&mut node.ledger, &serving.rt, "s1", None, Some("p1"), None).unwrap(),
    );
    node.ledger
        .settle_shared(hold.id, Some(900), node.rt.now())
        .unwrap();

    wait_until("the tick mirrors the settle", || {
        rig.holds_in("settled").len() == 1
    });
    assert_eq!(rig.state()["spent_settled"], 900);
    serving.stop();
}

#[test]
fn the_tick_backs_off_and_spawns_nothing_while_the_breaker_is_open() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let serving = Serving::start(&node, fast_tick());
    let first = allowed(
        shared_budget::admit(&mut node.ledger, &serving.rt, "s1", None, Some("p1"), None).unwrap(),
    );
    rig.set_mode("unavailable");
    // A different lane's failure opens the breaker; then work falls due.
    denied(
        shared_budget::admit(&mut node.ledger, &serving.rt, "s2", None, Some("p2"), None).unwrap(),
    );
    node.ledger
        .settle_shared(first.id, Some(900), node.rt.now())
        .unwrap();
    let calls = rig.total_calls();

    wait_until("four passes report the open breaker", || {
        serving.open_breaker_waits().len() >= 4
    });
    // 50 ms base: each stalled pass doubles the wait up to the 400 ms cap.
    let waits = serving.open_breaker_waits();
    assert_eq!(waits[..4].to_vec(), vec![100u64, 200, 400, 400]);
    assert_eq!(rig.total_calls(), calls, "nothing was spawned");
    assert!(rig.holds_in("settled").is_empty());
    serving.stop();
}

#[test]
fn the_reconcile_request_returns_the_pass_report() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    // A tick far longer than the test: only the request can drain.
    let slow = libra_governor_daemon::enterprise_tick::TickConfig {
        interval: Duration::from_secs(3_600),
        max_backoff: Duration::from_secs(3_600),
        max_calls: 2,
        wall_budget: Duration::from_secs(3),
    };
    let serving = Serving::start(&node, slow);
    let hold = allowed(
        shared_budget::admit(&mut node.ledger, &serving.rt, "s1", None, Some("p1"), None).unwrap(),
    );
    node.ledger
        .settle_shared(hold.id, Some(900), node.rt.now())
        .unwrap();

    let report = serving.reconcile(None, None);
    assert_eq!((report.calls, report.acked, report.backlog), (1, 1, 0));
    assert_eq!(report.paused, None);
    assert_eq!(rig.holds_in("settled").len(), 1);
    serving.stop();
}

#[test]
fn a_pass_starts_no_call_once_its_wall_budget_is_spent() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    for (session, prompt) in [("s1", "p1"), ("s2", "p2"), ("s3", "p3")] {
        let hold = allowed(node.admit(session, Some(prompt)));
        node.ledger
            .settle_shared(hold.id, Some(100), node.rt.now())
            .unwrap();
    }
    // Every connector call now takes 300 ms, past the 100 ms budget: the
    // first call is always allowed and no second one may start.
    rig.set_control(json!({"mode": "ok", "delay_ms": 300}));
    let limited = enterprise_budget::reconcile_pass_within(
        &mut node.ledger,
        &node.rt,
        8,
        Some(Duration::from_millis(100)),
    )
    .unwrap()
    .unwrap();
    assert_eq!((limited.report.calls, limited.backlog), (1, 2));

    rig.set_mode("ok");
    let rest = enterprise_budget::reconcile_pass(&mut node.ledger, &node.rt, 8)
        .unwrap()
        .unwrap();
    assert_eq!((rest.report.acked, rest.backlog), (2, 0));
}

#[test]
fn the_reconcile_request_honours_its_call_limit() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let slow = libra_governor_daemon::enterprise_tick::TickConfig::bounded(
        Duration::from_secs(3_600),
        Duration::from_secs(3_600),
    );
    let serving = Serving::start(&node, slow);
    for (session, prompt) in [("s1", "p1"), ("s2", "p2")] {
        let hold = allowed(
            shared_budget::admit(
                &mut node.ledger,
                &serving.rt,
                session,
                None,
                Some(prompt),
                None,
            )
            .unwrap(),
        );
        node.ledger
            .settle_shared(hold.id, Some(100), node.rt.now())
            .unwrap();
    }
    let report = serving.reconcile(Some(1), None);
    assert_eq!((report.calls, report.backlog), (1, 1));
    let report = serving.reconcile(None, None);
    assert_eq!((report.calls, report.backlog), (1, 0));
    serving.stop();
}

/// The three identity-invalid payloads the budget refuses today.
fn bad_identities() -> Vec<(&'static str, Option<&'static str>)> {
    vec![
        ("", None),
        ("execution-owner-v1:abc", None),
        ("s1", Some("")),
    ]
}

#[test]
fn an_invalid_identity_is_denied_never_refused_under_the_block() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    for (session, agent) in bad_identities() {
        let admit =
            shared_budget::admit(&mut node.ledger, &node.rt, session, agent, Some("p"), None)
                .unwrap();
        let (reason, detail) = denied(admit);
        assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid, "{session:?}");
        assert!(
            detail
                .as_deref()
                .is_some_and(|d| d.starts_with("identity_invalid:")),
            "{detail:?}"
        );
        let check = shared_budget::check(&node.ledger, &node.rt, session, agent, None).unwrap();
        let (reason, _) = denied(check);
        assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid, "{session:?}");
    }
    // Nothing was held, journalled or sent.
    assert_eq!(rig.calls("reserve") + rig.calls("balance"), 0);
    assert_eq!(node.sql_count("shared_pool_reservations"), 0);
    assert_eq!(node.sql_count("enterprise_budget_ops"), 0);
}

#[test]
fn an_invalid_identity_is_still_refused_without_the_block_or_for_codex() {
    let rig = Rig::new();
    // No block: exactly today's Refused answers.
    let mut plain = Node::build(&rig, 100_000, 1_000, false, true);
    for (session, agent) in bad_identities() {
        let admit = shared_budget::admit(
            &mut plain.ledger,
            &plain.rt,
            session,
            agent,
            Some("p"),
            None,
        )
        .unwrap();
        assert!(
            matches!(admit, SharedBudgetOutcome::Refused { .. }),
            "{admit:?}"
        );
        let check = shared_budget::check(&plain.ledger, &plain.rt, session, agent, None).unwrap();
        assert!(
            matches!(check, SharedBudgetOutcome::Refused { .. }),
            "{check:?}"
        );
    }
    // Block present, but a Codex lane: unchanged.
    let mut node = Node::new(&rig, 100_000, 1_000);
    let admit = shared_budget::admit(
        &mut node.ledger,
        &node.rt,
        "",
        None,
        Some("t"),
        Some("codex"),
    )
    .unwrap();
    assert!(
        matches!(admit, SharedBudgetOutcome::Refused { .. }),
        "{admit:?}"
    );
    assert_eq!(rig.calls("reserve"), 0);
}

/// Identity payloads that fail validation, including whitespace-only ones.
fn all_bad_identities() -> Vec<(&'static str, Option<&'static str>)> {
    let mut all = bad_identities();
    all.push(("   ", None));
    all.push(("s1", Some("  ")));
    all
}

#[test]
fn an_explicit_claude_code_provider_is_denied_like_the_default_under_the_block() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let mut plain = Node::build(&rig, 100_000, 1_000, false, true);
    let provider = Some("claude-code");
    for (session, agent) in all_bad_identities() {
        let admit = shared_budget::admit(
            &mut node.ledger,
            &node.rt,
            session,
            agent,
            Some("p"),
            provider,
        )
        .unwrap();
        let (reason, detail) = denied(admit);
        assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid, "{session:?}");
        assert!(detail.is_some_and(|d| d.starts_with("identity_invalid:")));
        let check = shared_budget::check(&node.ledger, &node.rt, session, agent, provider).unwrap();
        let (reason, _) = denied(check);
        assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid, "{session:?}");

        // The block-less path is unchanged.
        let check =
            shared_budget::check(&plain.ledger, &plain.rt, session, agent, provider).unwrap();
        assert!(
            matches!(check, SharedBudgetOutcome::Refused { .. }),
            "{check:?}"
        );
        let admit = shared_budget::admit(
            &mut plain.ledger,
            &plain.rt,
            session,
            agent,
            Some("p"),
            provider,
        )
        .unwrap();
        assert!(
            matches!(admit, SharedBudgetOutcome::Refused { .. }),
            "{admit:?}"
        );
    }
    assert_eq!(rig.calls("reserve") + rig.calls("balance"), 0);
    assert_eq!(node.sql_count("shared_pool_reservations"), 0);
}

/// Asserts the lane `session` has no hold and no acked op, and that Check
/// denies it: nothing proceeds without an acknowledged authority hold.
fn assert_no_turn_without_an_acked_hold(node: &Node, session: &str, rows_before: i64) {
    assert_eq!(node.sql_count("shared_pool_reservations"), rows_before);
    let check = shared_budget::check(&node.ledger, &node.rt, session, None, None).unwrap();
    let (reason, _) = denied(check);
    assert_eq!(reason, SharedBudgetDenyReason::AuthorityUnavailable);
}

#[test]
fn a_prompt_replay_is_denied_never_refused_under_the_block() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let mut plain = Node::build(&rig, 100_000, 1_000, false, true);
    for n in [&mut node, &mut plain] {
        let hold = allowed(n.admit("s1", Some("p1")));
        // The turn ends; a delayed Admit for the same prompt then replays.
        let now = n.rt.now();
        n.ledger.settle_shared(hold.id, Some(100), now).unwrap();
    }
    let rows = node.sql_count("shared_pool_reservations");

    let replay = node.admit("s1", Some("p1"));
    let (reason, detail) = denied(replay);
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("prompt_replay"));
    assert_eq!(rig.calls("reserve"), 1, "the replay asked nobody");
    assert_no_turn_without_an_acked_hold(&node, "s1", rows);

    // Without the block the same replay is the Refused it always was.
    let refused = plain.admit("s1", Some("p1"));
    assert!(
        matches!(refused, SharedBudgetOutcome::Refused { .. }),
        "{refused:?}"
    );
}

#[test]
fn a_pool_in_another_unit_is_denied_never_refused_under_the_block() {
    let rig = Rig::new();
    // Learn the month's pool id from a block-less probe.
    let mut probe = Node::build(&rig, 100_000, 1_000, false, true);
    let pool_id = allowed(probe.admit("probe", Some("p"))).pool_id;

    let mut node = Node::new(&rig, 100_000, 1_000);
    let mut plain = Node::build(&rig, 100_000, 1_000, false, true);
    for n in [&mut node, &mut plain] {
        let now = n.rt.now();
        n.ledger
            .ensure_pool(&PoolId(pool_id.clone()), &QuotaUnit::Tokens, 1_000, now)
            .unwrap();
    }

    let (reason, detail) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("pool_unit_mismatch"));
    assert_eq!(rig.calls("reserve"), 0);
    assert_eq!(node.sql_count("enterprise_budget_ops"), 0);
    // No hold of any kind was created. (Check is not asked here: it reads
    // the pool's remaining first, which a foreign-unit pool cannot answer.)
    assert_eq!(node.sql_count("shared_pool_reservations"), 0);

    let refused = plain.admit("s1", Some("p1"));
    assert!(
        matches!(refused, SharedBudgetOutcome::Refused { .. }),
        "{refused:?}"
    );
}

#[test]
fn a_key_conflict_is_denied_never_refused_under_the_block() {
    let rig = Rig::new();
    let mut node = Node::new(&rig, 100_000, 1_000);
    let mut plain = Node::build(&rig, 100_000, 1_000, false, true);
    for n in [&mut node, &mut plain] {
        // Another session creates the month's pool.
        let seed = allowed(n.admit("seed", Some("p0")));
        // A charge row squats on the idempotency key the next hold would use
        // (the daemon's own key spaces are disjoint; the ledger's is shared).
        let now = n.rt.now();
        let principal = PrincipalId(LOCAL_BUDGET_OWNER.to_string());
        n.ledger
            .charge_shared(libra_governor_ledger::SharedPoolChargeRequest {
                pool_id: &PoolId(seed.pool_id),
                principal_id: &principal,
                session_id: "s1",
                amount: 10,
                unit: &QuotaUnit::UsdCents,
                idempotency_key: "hold:2:s1|-|p2:p1",
                now,
                attribution: ExecutorAttribution::main_executor(Some(ChargeSource::TurnHold)),
                capacity_source: CapacitySource::LocalConfigured { cap: 100_000 },
                usage_known: true,
            })
            .unwrap();
    }
    let rows = node.sql_count("shared_pool_reservations");

    let (reason, detail) = denied(node.admit("s1", Some("p1")));
    assert_eq!(reason, SharedBudgetDenyReason::ConfigInvalid);
    assert_eq!(detail.as_deref(), Some("pool_key_conflict"));
    assert_eq!(rig.calls("reserve"), 1, "only the seed reserve was sent");
    assert_no_turn_without_an_acked_hold(&node, "s1", rows);

    let refused = plain.admit("s1", Some("p1"));
    assert!(
        matches!(refused, SharedBudgetOutcome::Refused { .. }),
        "{refused:?}"
    );
}
