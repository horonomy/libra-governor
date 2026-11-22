//! Black-box tests of `client::Client` against a fictional shell connector
//! (`tests/fixtures/connector.sh`). Every test that spawns a process holds
//! `SUBPROCESS_SERIAL`, as the quota-observation process tests do: the
//! runner serializes only fork/exec, and some tests wait out real
//! deadlines. Paths are absolute because the runner clears `PATH`.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use corporate_budget::binding::BindingError;
use corporate_budget::client::{CallError, Certainty, Client};
use corporate_budget::identity;
use corporate_budget::registration::Registration;
use corporate_budget::wire::{Amount, DenyCode, ErrorCode, ReserveResult};
use serde_json::{json, Value};
use tempfile::TempDir;

use common::{
    bytes, describe, error, registration_json, reserve_denied, reserve_granted, INSTALLATION_ID,
    RESERVE_ID,
};

static SUBPROCESS_SERIAL: Mutex<()> = Mutex::new(());

struct Rig {
    dir: TempDir,
    script: PathBuf,
    capture: PathBuf,
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/connector.sh")
}

fn registration_for(rig: &Rig, mode: &str, template: &Path, timeout_ms: u64) -> Registration {
    let mut value = registration_json(rig.script.to_str().unwrap());
    value["transport"]["args"] = json!([
        mode,
        template.to_str().unwrap(),
        rig.capture.to_str().unwrap()
    ]);
    value["timeout_ms"] = json!(timeout_ms);
    serde_json::from_value(value).unwrap()
}

fn approve(registration: Registration) -> Registration {
    let measured = identity::measure_identity(&registration).unwrap();
    identity::approve(registration, measured).unwrap()
}

/// An approved client whose connector replays `template` in `mode`.
fn connect(mode: &str, template: &Value, timeout_ms: u64) -> (Rig, Client) {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("connector.sh");
    fs::copy(fixture(), &script).unwrap();
    let template_path = dir.path().join("template.json");
    fs::write(&template_path, bytes(template)).unwrap();
    let rig = Rig {
        capture: dir.path().join("request.json"),
        script,
        dir,
    };
    let registration = approve(registration_for(&rig, mode, &template_path, timeout_ms));
    (rig, Client::new(registration, INSTALLATION_ID))
}

fn amount(raw: &str) -> Amount {
    Amount::parse(raw).unwrap()
}

fn reserve(client: &mut Client) -> Result<(), CallError> {
    client
        .reserve(RESERVE_ID, amount("1000"), LANE_REF)
        .map(|_| ())
}

/// 64 lowercase hex, as the outgoing request schema requires of `lane_ref`.
const LANE_REF: &str = "00000000000000000000000000000000000000000000000000000000000000ab";

#[test]
fn reserve_granted_round_trips_and_sends_the_expected_request() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (rig, mut client) = connect("ok", &reserve_granted(), 1500);

    let frame = client
        .reserve(RESERVE_ID, amount("1000"), LANE_REF)
        .unwrap();
    assert!(matches!(frame.result, ReserveResult::Granted { .. }));
    assert!(!client.breaker().is_open(Instant::now()));

    let request: Value = serde_json::from_slice(&fs::read(&rig.capture).unwrap()).unwrap();
    assert_eq!(request["op"], "reserve");
    assert_eq!(request["request_id"], RESERVE_ID);
    assert_eq!(request["installation_id"], INSTALLATION_ID);
    assert_eq!(request["lease_secs"], 7200);
    assert_eq!(request["amount"], "1000");
}

#[test]
fn exchange_refuses_an_untrusted_connector_without_spawning() {
    use corporate_budget::trust::TrustReason;
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (rig, mut client) = connect("ok", &reserve_granted(), 1500);

    // Digests are unchanged: only the directory's mode moves after approval.
    fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let refused = reserve(&mut client).unwrap_err();
    fs::set_permissions(rig.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(refused, CallError::Untrusted(TrustReason::WorldWritable));
    assert_eq!(refused.certainty(), Certainty::Definite);
    assert!(!refused.trips_breaker());
    assert!(!client.breaker().is_open(Instant::now()));
    // The connector writes the request it reads here when (and only when) it runs.
    assert!(
        !rig.capture.exists(),
        "the connector must not have been spawned"
    );

    // Once the directory is private again the same client works.
    assert!(reserve(&mut client).is_ok());
}

#[test]
fn authority_denial_is_a_success_frame_and_keeps_the_circuit_closed() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut client) = connect("ok", &reserve_denied(), 1500);

    let frame = client
        .reserve(RESERVE_ID, amount("1000"), LANE_REF)
        .unwrap();
    assert_eq!(
        frame.result,
        ReserveResult::Denied {
            code: DenyCode::RequestFenced
        }
    );
    assert!(!client.breaker().is_open(Instant::now()));
}

#[test]
fn describe_applies_the_capability_gate() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut ok) = connect("ok", &describe(), 1500);
    assert!(ok.describe().is_ok());

    let mut gauge_only = describe();
    gauge_only["result"]["capabilities"]["reserve"] = json!(false);
    let (_rig, mut incapable) = connect("ok", &gauge_only, 1500);
    assert_eq!(
        incapable.describe().unwrap_err(),
        CallError::Binding(BindingError::MissingCapability("reserve"))
    );
}

#[test]
fn hang_times_out_in_doubt_and_opens_the_circuit() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut client) = connect("hang", &reserve_granted(), 200);

    let started = Instant::now();
    let error = reserve(&mut client).unwrap_err();
    assert_eq!(error, CallError::Timeout);
    assert_eq!(error.certainty(), Certainty::InDoubt);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "deadline plus join graces must stay bounded"
    );
    assert!(client.breaker().is_open(Instant::now()));
}

#[test]
fn crash_and_crash_after_a_valid_frame_are_connector_failures() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for mode in ["crash", "crash_after_frame"] {
        let (_rig, mut client) = connect(mode, &reserve_granted(), 1500);
        let error = reserve(&mut client).unwrap_err();
        assert_eq!(error, CallError::Exit, "{mode}");
        assert!(error.is_in_doubt(), "{mode}");
        assert!(client.breaker().is_open(Instant::now()), "{mode}");
    }
}

#[test]
fn extra_output_and_garbage_are_rejected_in_doubt() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for mode in ["extra_output", "garbage"] {
        let (_rig, mut client) = connect(mode, &reserve_granted(), 1500);
        let error = reserve(&mut client).unwrap_err();
        assert_eq!(error, CallError::Garbage, "{mode}");
        assert!(error.is_in_doubt(), "{mode}");
    }
}

#[test]
fn oversized_response_is_rejected_in_doubt() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut client) = connect("oversized", &reserve_granted(), 1500);
    let error = reserve(&mut client).unwrap_err();
    assert_eq!(error, CallError::Oversize);
    assert!(error.is_in_doubt());
}

#[test]
fn wrong_pool_frame_is_wrong_pool_in_doubt_and_opens_the_circuit() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut frame = reserve_granted();
    frame["envelope"]["pool"]["account_fingerprint"] = json!("another-pool");
    let (_rig, mut client) = connect("ok", &frame, 1500);

    let error = reserve(&mut client).unwrap_err();
    assert_eq!(error, CallError::Binding(BindingError::PoolMismatch));
    assert_eq!(error.code(), Some(ErrorCode::WrongPool));
    assert!(error.is_in_doubt());
    assert!(client.breaker().is_open(Instant::now()));
}

#[test]
fn response_for_another_op_or_a_partial_grant_is_refused() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // Shaped like a reserve response so it decodes; only its `op` is wrong.
    let mut wrong_op = reserve_granted();
    wrong_op["op"] = json!("balance");
    let (_rig, mut client) = connect("ok", &wrong_op, 1500);
    assert_eq!(
        reserve(&mut client).unwrap_err(),
        CallError::Binding(BindingError::OpMismatch {
            expected: corporate_budget::wire::Op::Reserve,
            actual: corporate_budget::wire::Op::Balance,
        })
    );

    let mut partial = reserve_granted();
    partial["result"]["amount"] = json!("900");
    let (_rig, mut client) = connect("ok", &partial, 1500);
    assert_eq!(
        reserve(&mut client).unwrap_err(),
        CallError::Binding(BindingError::PartialGrant)
    );
    // Section 5: a partial grant opens the circuit, even though the frame
    // itself decoded and bound cleanly.
    assert!(client.breaker().is_open(Instant::now()));
}

#[test]
fn conflict_is_in_doubt_but_keeps_the_circuit_closed() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut client) = connect("ok", &error("conflict"), 1500);
    let error = reserve(&mut client).unwrap_err();
    assert!(matches!(
        error,
        CallError::Authority {
            code: ErrorCode::Conflict,
            ..
        }
    ));
    assert!(error.is_in_doubt());
    assert!(!client.breaker().is_open(Instant::now()));
}

#[test]
fn not_authorized_is_a_definite_refusal() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (_rig, mut client) = connect("ok", &error("not_authorized"), 1500);
    let error = reserve(&mut client).unwrap_err();
    assert_eq!(error.certainty(), Certainty::Definite);
    assert!(!client.breaker().is_open(Instant::now()));
}

#[test]
fn open_circuit_spawns_nothing() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (rig, mut client) = connect("crash", &reserve_granted(), 1500);
    assert_eq!(reserve(&mut client).unwrap_err(), CallError::Exit);

    fs::remove_file(&rig.capture).unwrap();
    let error = reserve(&mut client).unwrap_err();
    assert!(matches!(error, CallError::CircuitOpen { .. }));
    assert_eq!(error.certainty(), Certainty::Definite);
    assert!(!rig.capture.exists(), "an open circuit must not spawn");
}

#[test]
fn connector_changed_after_approval_is_refused_without_spawning() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (rig, mut client) = connect("ok", &reserve_granted(), 1500);
    let mut script = fs::read(&rig.script).unwrap();
    script.extend_from_slice(b"\n# changed after approval\n");
    fs::write(&rig.script, script).unwrap();

    let error = reserve(&mut client).unwrap_err();
    assert!(matches!(
        error,
        CallError::Identity(identity::IdentityError::ExecutableDigestMismatch { .. })
    ));
    assert_eq!(error.certainty(), Certainty::Definite);
    assert!(!rig.capture.exists(), "drift must be caught before spawn");
    assert!(!client.breaker().is_open(Instant::now()));
}

#[test]
fn unspawnable_connector_is_definite_and_opens_the_circuit() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("connector.sh");
    fs::copy(fixture(), &script).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    let rig = Rig {
        capture: dir.path().join("request.json"),
        script,
        dir,
    };
    let template = rig.dir.path().join("template.json");
    fs::write(&template, bytes(&reserve_granted())).unwrap();
    let mut client = Client::new(
        approve(registration_for(&rig, "ok", &template, 1500)),
        INSTALLATION_ID,
    );

    let error = reserve(&mut client).unwrap_err();
    assert_eq!(error, CallError::Spawn);
    assert_eq!(error.certainty(), Certainty::Definite);
    assert!(client.breaker().is_open(Instant::now()));
}

#[test]
fn timeout_above_the_cap_is_refused_and_the_effective_deadline_is_capped() {
    let _guard = SUBPROCESS_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (rig, mut over) = connect("ok", &reserve_granted(), 5000);
    assert!(matches!(
        reserve(&mut over).unwrap_err(),
        CallError::Registration(_)
    ));
    assert!(!rig.capture.exists());
    assert_eq!(over.effective_timeout(), Duration::from_millis(1500));

    let (_rig, short) = connect("ok", &reserve_granted(), 200);
    assert_eq!(short.effective_timeout(), Duration::from_millis(200));
}
