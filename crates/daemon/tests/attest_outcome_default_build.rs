//! Default-build negative control for `Request::AttestOutcome`
//! (ADR-0019 §1/§6, HORO-2904 PR-3). Always compiled, so a plain
//! `cargo test --workspace` proves the shipped default daemon has no
//! authoritative writer: it refuses the verb and leaves the ledger
//! byte-for-byte unchanged. The feature-enabled behaviour is covered by
//! `trusted_attest_outcome.rs`.

mod common;

use std::io::BufReader;
use std::os::unix::net::UnixStream;

use libra_governor_domain::ExecutionOutcome;
use libra_governor_ledger::LedgerStore;
use libra_governor_protocol::{
    wire, Request, RequestEnvelope, Response, ResponseEnvelope, TaskSummary, PROTOCOL_VERSION,
};

fn send(
    listener: &std::os::unix::net::UnixListener,
    socket_path: &std::path::Path,
    ledger: &mut LedgerStore,
    current_task: &mut Option<TaskSummary>,
    config: &libra_governor_daemon::DaemonConfig,
    request: Request,
) -> Response {
    let socket_path = socket_path.to_path_buf();
    let client = std::thread::spawn(move || {
        let client = UnixStream::connect(&socket_path).unwrap();
        let envelope = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request,
        };
        wire::write_message(&client, &envelope).unwrap();
        let response: ResponseEnvelope =
            wire::read_message(BufReader::new(client.try_clone().unwrap())).unwrap();
        response.response
    });
    let (stream, _) = listener.accept().unwrap();
    libra_governor_daemon::handle_connection(stream, ledger, current_task, config).unwrap();
    client.join().unwrap()
}

#[test]
fn a_default_daemon_refuses_attest_outcome_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = common::daemon_config(dir.path(), common::generous_policy(), Default::default());
    let listener = libra_governor_daemon::bind_or_detect_running(&config.socket_path).unwrap();
    let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
    let mut current_task = None;

    let preflight = send(
        &listener,
        &config.socket_path,
        &mut ledger,
        &mut current_task,
        &config,
        Request::Preflight {
            agent_id: None,
            provider: None,
            task_hint: "default build attest negative control".to_string(),
            cwd: common::fixture_repo(),
            session_id: "default-attest-negative".to_string(),
        },
    );
    let Response::Preflight(preflight) = preflight else {
        panic!("expected Preflight, got {preflight:?}");
    };

    let before = common::ledger_fingerprint(&config.ledger_path);
    let response = send(
        &listener,
        &config.socket_path,
        &mut ledger,
        &mut current_task,
        &config,
        Request::AttestOutcome {
            task_id: preflight.task_id,
            plan_id: Some(preflight.plan_id),
            idempotency_key: "default-attest-negative-key".to_string(),
            outcome: ExecutionOutcome::Completed {
                evidence: vec!["https://ci.example.com/runs/1".to_string()],
            },
        },
    );
    let after = common::ledger_fingerprint(&config.ledger_path);

    assert!(
        matches!(response, Response::Error { .. }),
        "a default daemon must refuse AttestOutcome, got {response:?}"
    );
    assert_eq!(
        before, after,
        "a refused AttestOutcome must write nothing to the ledger"
    );
}
