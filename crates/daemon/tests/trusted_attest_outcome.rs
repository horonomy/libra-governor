//! `Request::AttestOutcome` in trusted-principal mode (ADR-0019 §1/§3,
//! HORO-2904 PR-3). Compiled only with `--features trusted-principal`.
//!
//! Peer classification here is the real kernel path (`peer_uid` +
//! `classify`): every connection in this file comes from this test
//! process, so "the provider" and "the agent" are selected by which side
//! of the pinned config this process's own uid is placed on. That proves
//! the server-side authority gate end to end on whatever uid runs the
//! test. It does NOT prove the two-OS-user boundary (separate accounts,
//! directory modes, `/proc`/`ptrace` denial): that is the Docker harness
//! under `harness/two-principal/`.

#![cfg(feature = "trusted-principal")]

mod common;

use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use libra_governor_daemon::trusted_principal::peer::{classify, peer_uid};
use libra_governor_daemon::trusted_principal::serve::handle_trusted_connection;
use libra_governor_daemon::trusted_principal::TrustedPrincipalConfig;
use libra_governor_domain::{ExecutionOutcome, PlanId, TaskId};
use libra_governor_ledger::LedgerStore;
use libra_governor_protocol::{
    wire, OutcomeRecordedOutcome, Request, RequestEnvelope, Response, ResponseEnvelope,
    SignedOutcomeClaimWire, TaskSummary, PROTOCOL_VERSION,
};

const PROVIDER_ID: &str = "operator:lg-provider";

fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// This process is the provider; some other uid is the only agent.
fn config_with_self_as_provider() -> TrustedPrincipalConfig {
    pinned(own_uid(), own_uid() + 1)
}

/// This process is the (only) agent; some other uid is the provider.
fn config_with_self_as_agent() -> TrustedPrincipalConfig {
    pinned(own_uid() + 1, own_uid())
}

fn pinned(provider_uid: u32, agent_uid: u32) -> TrustedPrincipalConfig {
    TrustedPrincipalConfig {
        provider_uid,
        agent_uids: vec![agent_uid],
        provider_id: PROVIDER_ID.to_string(),
        state_dir: PathBuf::from("/var/lib/libra-governor"),
        socket_dir: PathBuf::from("/run/libra-governor"),
        connection_timeout_ms: 5000,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    config: libra_governor_daemon::DaemonConfig,
    listener: UnixListener,
    ledger: LedgerStore,
    current_task: Option<TaskSummary>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config =
            common::daemon_config(dir.path(), common::generous_policy(), Default::default());
        let listener = libra_governor_daemon::bind_or_detect_running(&config.socket_path).unwrap();
        let ledger = LedgerStore::open(&config.ledger_path).unwrap();
        Fixture {
            _dir: dir,
            config,
            listener,
            ledger,
            current_task: None,
        }
    }

    fn ledger_path(&self) -> &Path {
        &self.config.ledger_path
    }

    fn client(&self, request: Request) -> std::thread::JoinHandle<Response> {
        let socket_path = self.config.socket_path.clone();
        std::thread::spawn(move || {
            let client = UnixStream::connect(&socket_path).unwrap();
            let envelope = RequestEnvelope {
                protocol_version: PROTOCOL_VERSION,
                request,
            };
            wire::write_message(&client, &envelope).unwrap();
            let response: ResponseEnvelope =
                wire::read_message(BufReader::new(client.try_clone().unwrap())).unwrap();
            response.response
        })
    }

    /// One request through the default-mode handler: setup only (creating
    /// a task and finalizing it). Never used for the behaviour under test.
    fn send_default(&mut self, request: Request) -> Response {
        let client = self.client(request);
        let (stream, _) = self.listener.accept().unwrap();
        libra_governor_daemon::handle_connection(
            stream,
            &mut self.ledger,
            &mut self.current_task,
            &self.config,
        )
        .unwrap();
        client.join().unwrap()
    }

    /// One request through the trusted-mode handler, classified by the
    /// kernel-reported peer uid against `trusted`.
    fn send_trusted(&mut self, trusted: &TrustedPrincipalConfig, request: Request) -> Response {
        let client = self.client(request);
        let (stream, _) = self.listener.accept().unwrap();
        let class = classify(peer_uid(&stream).unwrap(), trusted)
            .expect("this test process must be classifiable");
        handle_trusted_connection(
            stream,
            class,
            &mut self.ledger,
            &mut self.current_task,
            &self.config,
            trusted,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        client.join().unwrap()
    }

    fn admit_task(&mut self, session_id: &str) -> (TaskId, PlanId) {
        let response = self.send_default(Request::Preflight {
            agent_id: None,
            provider: None,
            task_hint: "attest outcome test".to_string(),
            cwd: common::fixture_repo(),
            session_id: session_id.to_string(),
        });
        match response {
            Response::Preflight(result) => (result.task_id, result.plan_id),
            other => panic!("expected Preflight, got {other:?}"),
        }
    }

    fn finalize(&mut self, session_id: &str) {
        let response = self.send_default(Request::Finalize {
            agent_id: None,
            prompt_id: None,
            session_id: session_id.to_string(),
            model: None,
            provider: None,
            transcript_path: None,
        });
        assert!(matches!(response, Response::Finalize(_)));
    }
}

fn completed() -> ExecutionOutcome {
    ExecutionOutcome::Completed {
        evidence: vec!["https://ci.example.com/runs/1".to_string()],
    }
}

fn attest(task_id: TaskId, plan_id: PlanId, key: &str) -> Request {
    Request::AttestOutcome {
        task_id,
        plan_id: Some(plan_id),
        idempotency_key: key.to_string(),
        outcome: completed(),
    }
}

fn verify_conn(ledger_path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(ledger_path).unwrap()
}

fn attestation_count(ledger_path: &Path, task_id: TaskId) -> i64 {
    verify_conn(ledger_path)
        .query_row(
            "SELECT COUNT(*) FROM outcome_attestations WHERE task_id = ?1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

// ---------------------------------------------------------------------
// POSITIVE: a provider-class peer's attestation is authoritative.
// ---------------------------------------------------------------------

#[test]
fn a_provider_peer_attestation_is_stored_authoritative_under_the_pinned_provider_id() {
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_provider();
    let (task_id, plan_id) = fx.admit_task("attest-positive");
    fx.finalize("attest-positive");

    let response = fx.send_trusted(&trusted, attest(task_id, plan_id, "attest-positive-key"));

    let Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(result)) = response else {
        panic!("expected Recorded, got {response:?}");
    };
    assert!(result.authoritative);
    assert!(
        result.receipt_updated,
        "an authoritative Completed attestation at the current revision promotes the receipt"
    );
    assert_eq!(result.contract_revision, Some(1));

    let (authoritative, source, stored_source_id): (bool, String, Option<String>) =
        verify_conn(fx.ledger_path())
            .query_row(
                "SELECT authoritative, source, source_id FROM outcome_attestations \
                 WHERE task_id = ?1",
                [task_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert!(authoritative);
    assert_eq!(source, "provider");
    assert_eq!(stored_source_id.as_deref(), Some(PROVIDER_ID));
}

#[test]
fn replaying_the_same_attestation_is_a_duplicate_not_a_second_row() {
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_provider();
    let (task_id, plan_id) = fx.admit_task("attest-replay");

    let first = fx.send_trusted(&trusted, attest(task_id, plan_id, "attest-replay-key"));
    assert!(matches!(
        first,
        Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(_))
    ));
    let second = fx.send_trusted(&trusted, attest(task_id, plan_id, "attest-replay-key"));
    assert_eq!(
        second,
        Response::OutcomeRecorded(OutcomeRecordedOutcome::Duplicate)
    );
    assert_eq!(attestation_count(fx.ledger_path(), task_id), 1);
}

// ---------------------------------------------------------------------
// NEGATIVE: an agent-class peer can never produce authority.
// ---------------------------------------------------------------------

#[test]
fn an_agent_peer_attest_outcome_is_an_error_and_writes_nothing() {
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_agent();
    let (task_id, plan_id) = fx.admit_task("attest-agent");
    let before = common::ledger_fingerprint(fx.ledger_path());

    let response = fx.send_trusted(&trusted, attest(task_id, plan_id, "attest-agent-key"));

    assert!(
        matches!(response, Response::Error { .. }),
        "expected Error, got {response:?}"
    );
    assert_eq!(attestation_count(fx.ledger_path(), task_id), 0);
    assert_eq!(
        before,
        common::ledger_fingerprint(fx.ledger_path()),
        "a refused AttestOutcome must leave every ledger table unchanged"
    );
}

#[test]
fn an_agent_record_outcome_with_a_self_made_signed_claim_is_stored_unverified() {
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_agent();
    let (task_id, plan_id) = fx.admit_task("attest-forged-claim");
    fx.finalize("attest-forged-claim");

    let response = fx.send_trusted(
        &trusted,
        Request::RecordOutcome {
            task_id,
            plan_id: Some(plan_id),
            // The agent claims the operator's own identity.
            source_id: PROVIDER_ID.to_string(),
            idempotency_key: "attest-forged-claim-key".to_string(),
            outcome: completed(),
            signed_claim: Some(SignedOutcomeClaimWire {
                issued_at: 1_700_000_000,
                signature: "v1=00000000000000000000000000000000".to_string(),
            }),
        },
    );

    let Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(result)) = response else {
        panic!("expected Recorded, got {response:?}");
    };
    assert!(!result.authoritative);
    assert!(
        !result.receipt_updated,
        "an unverified self-claim must never promote a receipt"
    );

    let (authoritative, source, stored_source_id): (bool, String, Option<String>) =
        verify_conn(fx.ledger_path())
            .query_row(
                "SELECT authoritative, source, source_id FROM outcome_attestations \
                 WHERE task_id = ?1",
                [task_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert!(!authoritative);
    assert_eq!(source, "unverified");
    // The agent-supplied source_id is stored namespaced, never as the
    // pinned provider_id.
    assert_ne!(stored_source_id.as_deref(), Some(PROVIDER_ID));
    assert_eq!(
        stored_source_id.as_deref(),
        Some("unverified:operator:lg-provider")
    );
}

#[test]
fn a_provider_peer_record_outcome_is_still_unverified() {
    // Authority is the AttestOutcome verb alone: RecordOutcome stays
    // non-authoritative even from the provider uid (ADR-0019 §3).
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_provider();
    let (task_id, plan_id) = fx.admit_task("attest-record-from-provider");

    let response = fx.send_trusted(
        &trusted,
        Request::RecordOutcome {
            task_id,
            plan_id: Some(plan_id),
            source_id: "operator".to_string(),
            idempotency_key: "attest-record-from-provider-key".to_string(),
            outcome: completed(),
            signed_claim: None,
        },
    );
    let Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(result)) = response else {
        panic!("expected Recorded, got {response:?}");
    };
    assert!(!result.authoritative);
}

// ---------------------------------------------------------------------
// R2 characterization (ADR-0019 §4): revision churn.
// ---------------------------------------------------------------------

/// Documents a gap that exists today, deliberately asserted so that
/// closing it later is a visible, reviewed change (ADR-0019 R2 /
/// ADR-0017 Decision 5): every `Preflight` drafts the next contract
/// revision, and an attestation binds to the revision current when it was
/// recorded, so one more ordinary prompt leaves the attested completion
/// bound to a revision that is no longer the task's current one.
#[test]
fn a_preflight_after_attestation_unscopes_completion_today() {
    let mut fx = Fixture::new();
    let trusted = config_with_self_as_provider();
    let (task_id, plan_id) = fx.admit_task("attest-r2");

    let response = fx.send_trusted(&trusted, attest(task_id, plan_id, "attest-r2-key"));
    assert!(matches!(
        response,
        Response::OutcomeRecorded(OutcomeRecordedOutcome::Recorded(_))
    ));

    let authoritative_at_current_revision = |path: &Path| -> i64 {
        verify_conn(path)
            .query_row(
                "SELECT COUNT(*) FROM outcome_attestations \
                 WHERE task_id = ?1 AND authoritative = 1 AND outcome_kind = 'completed' \
                   AND contract_revision = \
                       (SELECT MAX(revision) FROM contracts WHERE task_id = ?1)",
                [task_id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(authoritative_at_current_revision(fx.ledger_path()), 1);

    // Same session, no Finalize: the task is reused and gets revision 2.
    let (second_task_id, _) = fx.admit_task("attest-r2");
    assert_eq!(second_task_id, task_id, "precondition: the task is reused");

    assert_eq!(
        authoritative_at_current_revision(fx.ledger_path()),
        0,
        "R2: the authoritative completion no longer binds to the current revision \
         (this assertion documents the open gap; update it deliberately when closed)"
    );
}
