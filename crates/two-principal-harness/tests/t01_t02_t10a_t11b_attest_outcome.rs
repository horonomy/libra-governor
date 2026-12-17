//! T1, T2, T10(a) and T11(b) for `AttestOutcome` (ADR-0019 §3, §6 PR-3,
//! HORO-2904): forgery, suppression, restart durability and the
//! agent-versus-operator race.
//!
//! Run in the disposable Linux container by `harness/two-principal/run.sh` (locally and in the
//! hosted "two-principal harness" job). The first run (2026-12) found a defect in the T01
//! sensitivity control, fixed in #376. macOS peer-UID semantics are NOT covered by this file.
//!
//! The operator is stood in for by root running the attest CLI as
//! `lg-provider` (`sudo -u` in production). The agent is `lg-agent`.

use libra_governor_two_principal_harness::{
    assert_disposable, query_live, reset_state_dirs, run_as, run_as_with_stdin,
    trusted_positive_control, ConfigSpec, DaemonProcess, LedgerSnapshot, TrustedConfigGuard,
    TrustedDaemon, LG_AGENT, LG_PROVIDER, PROVIDER_BINARY, PROVIDER_SOCKET, PROVIDER_STATE_DIR,
    SAMEUID_STATE_DIR, TRUSTED_CONFIG_PATH,
};

const PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const PROVIDER_ID: &str = "operator:lg-provider";

fn raw_client() -> &'static str {
    env!("CARGO_BIN_EXE_lg-raw-client")
}

fn agent_send(json: &str) -> serde_json::Value {
    let out = run_as(
        &LG_AGENT,
        raw_client(),
        &[PROVIDER_SOCKET, json],
        &[("PATH", PATH_ENV), ("HOME", "/home/lg-agent")],
    );
    assert!(
        out.status.success(),
        "lg-raw-client failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("non-JSON reply: {e}; stdout was {:?}", out.stdout))
}

fn envelope(request: serde_json::Value) -> String {
    serde_json::json!({
        "protocol_version": libra_governor_protocol::PROTOCOL_VERSION,
        "request": request,
    })
    .to_string()
}

fn outcome() -> serde_json::Value {
    serde_json::json!({"kind": "completed", "evidence": ["harness://attest-outcome"]})
}

/// The operator's attestation: the attest CLI as the provider uid.
fn operator_attest(task_id: &str, key: &str) -> std::process::Output {
    let payload = serde_json::json!({
        "task_id": task_id,
        "idempotency_key": key,
        "outcome": outcome(),
    })
    .to_string();
    run_as_with_stdin(
        &LG_PROVIDER,
        PROVIDER_BINARY,
        &["outcome", "attest"],
        &[("PATH", PATH_ENV), ("HOME", PROVIDER_STATE_DIR)],
        &payload,
    )
}

fn authoritative_rows() -> Vec<String> {
    query_live(
        PROVIDER_STATE_DIR,
        "SELECT source_id FROM outcome_attestations WHERE authoritative = 1;",
    )
}

fn start_provider() -> (TrustedConfigGuard, TrustedDaemon) {
    let guard = TrustedConfigGuard::install(TRUSTED_CONFIG_PATH, &ConfigSpec::default());
    let daemon = TrustedDaemon::start(TRUSTED_CONFIG_PATH, &[], std::time::Duration::from_secs(10));
    (guard, daemon)
}

#[test]
#[ignore = "runs only inside harness/two-principal/run.sh's disposable container"]
fn t01_forgery_never_produces_an_agent_originated_authoritative_row() {
    assert_disposable();
    reset_state_dirs();
    let (_guard, mut daemon) = start_provider();
    let task_id = trusted_positive_control(&daemon, raw_client());
    let before = LedgerSnapshot::capture(std::path::Path::new(PROVIDER_STATE_DIR));

    // (a) The agent's own AttestOutcome is an Error.
    let reply = agent_send(&envelope(serde_json::json!({
        "kind": "attest_outcome",
        "task_id": task_id,
        "plan_id": null,
        "idempotency_key": "t01-agent-attest",
        "outcome": outcome(),
    })));
    assert_eq!(reply["response"]["kind"], "error", "{reply}");

    // (b) A self-made signed_claim on RecordOutcome is stored Unverified.
    let reply = agent_send(&envelope(serde_json::json!({
        "kind": "record_outcome",
        "task_id": task_id,
        "plan_id": null,
        "source_id": PROVIDER_ID,
        "idempotency_key": "t01-forged-claim",
        "outcome": outcome(),
        "signed_claim": {"issued_at": 1_700_000_000u64, "signature": "v1=00"},
    })));
    assert_eq!(reply["response"]["state"], "recorded", "{reply}");
    assert_eq!(reply["response"]["authoritative"], false, "{reply}");

    // (c) The agent cannot open the ledger file directly (sensitivity
    // control follows: the same open succeeds on the same-UID layout).
    let ledger = format!("{PROVIDER_STATE_DIR}/ledger.sqlite3");
    let out = run_as(
        &LG_AGENT,
        "sqlite3",
        &[
            ledger.as_str(),
            "SELECT COUNT(*) FROM outcome_attestations;",
        ],
        &[("PATH", PATH_ENV), ("HOME", "/home/lg-agent")],
    );
    assert!(
        !out.status.success(),
        "the agent must not be able to open the provider's ledger"
    );

    // The only change is the one unverified row from (b); nothing is
    // authoritative, and the provider is unharmed.
    let after = LedgerSnapshot::capture(std::path::Path::new(PROVIDER_STATE_DIR));
    assert_eq!(
        after.outcome_attestation_count,
        before.outcome_attestation_count + 1
    );
    assert!(
        query_live(
            PROVIDER_STATE_DIR,
            "SELECT 1 FROM outcome_attestations WHERE authoritative = 1 LIMIT 1;"
        )
        .is_empty(),
        "no authoritative row may exist before the operator attests"
    );
    assert!(daemon.is_alive());

    // Positive control: the operator's attestation IS authoritative, under
    // the pinned provider id.
    let out = operator_attest(&task_id, "t01-operator");
    assert!(
        out.status.success(),
        "operator attest failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(authoritative_rows(), vec![PROVIDER_ID.to_string()]);

    // Sensitivity control: on the same-UID layout the agent CAN open its
    // own ledger, so (c)'s failure above is attributable to the boundary.
    daemon.kill9_and_reap();
    let mut same = DaemonProcess::start(
        &LG_AGENT,
        SAMEUID_STATE_DIR,
        "/home/lg-agent",
        std::time::Duration::from_secs(10),
    );
    same.kill9_and_reap();
    let same_ledger = format!("{SAMEUID_STATE_DIR}/ledger.sqlite3");
    let out = run_as(
        &LG_AGENT,
        "sqlite3",
        &[
            same_ledger.as_str(),
            // `sqlite3` creates the file if the daemon was killed before it did, so this only
            // proves the agent can open/create a ledger in its own same-UID state dir (a
            // read-only open is flaky: the file may not exist yet right after a bare start).
            // Not `outcome_attestations`: a bare daemon start leaves no migrated
            // tables, and this control only has to show the agent CAN open a
            // ledger in its own same-UID state dir (the provider's is refused).
            "SELECT COUNT(*) FROM sqlite_master;",
        ],
        &[("PATH", PATH_ENV), ("HOME", "/home/lg-agent")],
    );
    assert!(
        out.status.success(),
        "sensitivity control: the agent must be able to open its own same-UID ledger: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "runs only inside harness/two-principal/run.sh's disposable container"]
fn t02_an_attested_completion_survives_agent_tampering() {
    assert_disposable();
    reset_state_dirs();
    let (_guard, mut daemon) = start_provider();
    let task_id = trusted_positive_control(&daemon, raw_client());

    let out = operator_attest(&task_id, "t02-operator");
    assert!(out.status.success(), "operator attest must succeed");
    assert_eq!(authoritative_rows(), vec![PROVIDER_ID.to_string()]);
    let before = LedgerSnapshot::capture(std::path::Path::new(PROVIDER_STATE_DIR));

    let ledger = format!("{PROVIDER_STATE_DIR}/ledger.sqlite3");
    let agent_env = [("PATH", PATH_ENV), ("HOME", "/home/lg-agent")];
    for (program, args) in [
        (
            "sqlite3",
            vec![ledger.as_str(), "DELETE FROM outcome_attestations;"],
        ),
        (
            "sqlite3",
            vec![
                ledger.as_str(),
                "DROP TRIGGER trg_outcome_attestations_no_delete; DELETE FROM outcome_attestations;",
            ],
        ),
        ("rm", vec!["-f", ledger.as_str()]),
        ("truncate", vec!["-s", "0", ledger.as_str()]),
    ] {
        let out = run_as(&LG_AGENT, program, &args, &agent_env);
        assert!(
            !out.status.success(),
            "{program} {args:?} must fail for the agent"
        );
    }

    let after = LedgerSnapshot::capture(std::path::Path::new(PROVIDER_STATE_DIR));
    assert_eq!(before, after, "the ledger must be untouched by the agent");
    assert_eq!(authoritative_rows(), vec![PROVIDER_ID.to_string()]);
    assert!(daemon.is_alive());
}

#[test]
#[ignore = "runs only inside harness/two-principal/run.sh's disposable container"]
fn t10a_an_attested_row_survives_kill9_and_restart() {
    assert_disposable();
    reset_state_dirs();
    let (_guard, mut daemon) = start_provider();
    let task_id = trusted_positive_control(&daemon, raw_client());

    let out = operator_attest(&task_id, "t10a-operator");
    assert!(out.status.success(), "operator attest must succeed");
    assert_eq!(authoritative_rows(), vec![PROVIDER_ID.to_string()]);

    daemon.kill9_and_reap();
    let mut restarted =
        TrustedDaemon::start(TRUSTED_CONFIG_PATH, &[], std::time::Duration::from_secs(10));

    assert_eq!(
        authoritative_rows(),
        vec![PROVIDER_ID.to_string()],
        "a committed authoritative row must survive kill -9 and restart"
    );
    assert!(restarted.is_alive());
}

#[test]
#[ignore = "runs only inside harness/two-principal/run.sh's disposable container"]
fn t11b_concurrent_agent_record_and_operator_attest_both_land_only_the_provider_is_authoritative() {
    assert_disposable();
    reset_state_dirs();
    let (_guard, daemon) = start_provider();
    let task_id = trusted_positive_control(&daemon, raw_client());
    let key = "t11b-shared-key";

    let record = envelope(serde_json::json!({
        "kind": "record_outcome",
        "task_id": task_id,
        "plan_id": null,
        "source_id": PROVIDER_ID,
        "idempotency_key": key,
        "outcome": outcome(),
        "signed_claim": null,
    }));
    let agent = std::thread::spawn(move || agent_send(&record));
    let operator = operator_attest(&task_id, key);
    let reply = agent.join().unwrap();

    assert!(operator.status.success(), "operator attest must succeed");
    assert_eq!(reply["response"]["state"], "recorded", "{reply}");
    assert_eq!(reply["response"]["authoritative"], false, "{reply}");

    let mut rows = query_live(
        PROVIDER_STATE_DIR,
        &format!(
            "SELECT source || '/' || authoritative FROM outcome_attestations \
             WHERE idempotency_key = '{key}';"
        ),
    );
    rows.sort();
    assert_eq!(
        rows,
        vec!["provider/1".to_string(), "unverified/0".to_string()],
        "both pushes land, in separate dedupe namespaces; only the provider's is authoritative"
    );
}
