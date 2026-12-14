//! R2 (ADR-0019 §4, ADR-0017 Decision 5): revision churn. Deliberately
//! named characterization test: it asserts today's gap exists, so closing
//! it later is a visible, reviewed change.
//!
//! WRITTEN BUT NOT RUN by the author: no Docker in the authoring session.

use libra_governor_two_principal_harness::{
    assert_disposable, query_live, reset_state_dirs, run_as, run_as_with_stdin, ConfigSpec,
    TrustedConfigGuard, TrustedDaemon, LG_AGENT, LG_PROVIDER, PROVIDER_BINARY, PROVIDER_SOCKET,
    PROVIDER_STATE_DIR, TRUSTED_CONFIG_PATH,
};

const PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

fn agent_preflight() -> serde_json::Value {
    let json = serde_json::json!({
        "protocol_version": libra_governor_protocol::PROTOCOL_VERSION,
        "request": {
            "kind": "preflight",
            "task_hint": "r2 revision churn",
            "cwd": "",
            "session_id": "r2-revision-churn",
        }
    })
    .to_string();
    let out = run_as(
        &LG_AGENT,
        env!("CARGO_BIN_EXE_lg-raw-client"),
        &[PROVIDER_SOCKET, json.as_str()],
        &[("PATH", PATH_ENV), ("HOME", "/home/lg-agent")],
    );
    assert!(
        out.status.success(),
        "preflight failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("non-JSON reply: {e}; stdout was {:?}", out.stdout))
}

fn authoritative_at_current_revision(task_id: &str) -> usize {
    query_live(
        PROVIDER_STATE_DIR,
        &format!(
            "SELECT COUNT(*) FROM outcome_attestations \
             WHERE task_id = '{task_id}' AND authoritative = 1 AND outcome_kind = 'completed' \
               AND contract_revision = \
                   (SELECT MAX(revision) FROM contracts WHERE task_id = '{task_id}');"
        ),
    )
    .first()
    .and_then(|s| s.parse().ok())
    .expect("COUNT(*) row")
}

#[test]
#[ignore = "runs only inside harness/two-principal/run.sh's disposable container"]
fn a_preflight_after_attestation_unscopes_completion_today() {
    assert_disposable();
    reset_state_dirs();
    let _guard = TrustedConfigGuard::install(TRUSTED_CONFIG_PATH, &ConfigSpec::default());
    let _daemon =
        TrustedDaemon::start(TRUSTED_CONFIG_PATH, &[], std::time::Duration::from_secs(10));

    let first = agent_preflight();
    let task_id = first["response"]["task_id"]
        .as_str()
        .expect("task_id")
        .to_string();
    let plan_id = first["response"]["plan_id"]
        .as_str()
        .expect("plan_id")
        .to_string();

    let payload = serde_json::json!({
        "task_id": task_id,
        "plan_id": plan_id,
        "idempotency_key": "r2-operator",
        "outcome": {"kind": "completed", "evidence": ["harness://r2"]},
    })
    .to_string();
    let out = run_as_with_stdin(
        &LG_PROVIDER,
        PROVIDER_BINARY,
        &["outcome", "attest"],
        &[("PATH", PATH_ENV), ("HOME", PROVIDER_STATE_DIR)],
        &payload,
    );
    assert!(
        out.status.success(),
        "operator attest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(authoritative_at_current_revision(&task_id), 1);

    // One more ordinary prompt in the same session drafts revision 2.
    let second = agent_preflight();
    assert_eq!(
        second["response"]["task_id"].as_str(),
        Some(task_id.as_str())
    );

    assert_eq!(
        authoritative_at_current_revision(&task_id),
        0,
        "R2: the attested completion no longer binds to the current revision (open gap; \
         update this assertion deliberately when it is closed)"
    );
}
