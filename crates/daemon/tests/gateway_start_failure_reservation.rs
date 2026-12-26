//! HORO-3139 / LG01-T07: when the configured gateway did NOT start, the task's work envelope must
//! still be reserved at plan level (nothing else holds it); when it did start, per-request gateway
//! reservations replace it. The decision follows the gateway that is actually running, not the
//! presence of `config.gateway`.
//!
//! Real `begin_gateway` (a real gateway thread / a real failing credential command), a real ledger
//! and the real Preflight handler. Files live in a retained (never deleted) temporary directory.

mod common;

use common::{fixture_repo, generous_policy};
use std::io::BufReader;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use libra_governor_daemon::shared_budget::GatewayRun;
use libra_governor_daemon::DaemonConfig;
use libra_governor_domain::{ReservationClass, ReservationState};
use libra_governor_gateway::config::{GatewayConfig, GatewayCredentialMode};
use libra_governor_gateway::credential::CredentialCommand;
use libra_governor_ledger::LedgerStore;
use libra_governor_protocol::{
    wire, Request, RequestEnvelope, Response, ResponseEnvelope, PROTOCOL_VERSION,
};

fn credential_command(shell: &str) -> GatewayCredentialMode {
    GatewayCredentialMode::GovernorHeld {
        credential: CredentialCommand::new("/bin/sh", vec!["-c".to_string(), shell.to_string()]),
    }
}

fn free_addr() -> std::net::SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn config(dir: &Path, credential: GatewayCredentialMode) -> DaemonConfig {
    let mut config = common::daemon_config(dir, generous_policy(), Default::default());
    config.gateway = Some(GatewayConfig::new(
        free_addr(),
        dir.join("gateway.token"),
        credential,
    ));
    config
}

fn preflight(config: &DaemonConfig, ledger: &mut LedgerStore, session: &str) -> uuid::Uuid {
    let listener = UnixListener::bind(&config.socket_path).unwrap();
    let socket = config.socket_path.clone();
    let session = session.to_string();
    let client = std::thread::spawn(move || {
        let stream = UnixStream::connect(&socket).unwrap();
        let envelope = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request: Request::Preflight {
                agent_id: None,
                provider: None,
                task_hint: "fix the login bug".to_string(),
                cwd: fixture_repo(),
                session_id: session,
            },
        };
        wire::write_message(&stream, &envelope).unwrap();
        let reply: ResponseEnvelope =
            wire::read_message(BufReader::new(stream.try_clone().unwrap())).unwrap();
        reply.response
    });
    let (stream, _) = listener.accept().unwrap();
    libra_governor_daemon::handle_connection(stream, ledger, &mut None, config).unwrap();
    match client.join().unwrap() {
        Response::Preflight(result) => result.task_id.0,
        other => panic!("expected a Preflight response, got {other:?}"),
    }
}

fn active_required_work(ledger: &LedgerStore, task: uuid::Uuid) -> usize {
    ledger
        .reservations_for_task(libra_governor_domain::TaskId(task))
        .unwrap()
        .iter()
        .filter(|r| {
            r.class == ReservationClass::RequiredWork && r.state == ReservationState::Active
        })
        .count()
}

fn retained_dir() -> PathBuf {
    tempfile::tempdir().unwrap().keep()
}

#[test]
fn a_gateway_whose_credential_command_fails_still_gets_one_plan_level_reservation() {
    let dir = retained_dir();
    let config = config(&dir, credential_command("exit 1"));
    let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();

    let started = libra_governor_daemon::begin_gateway(&mut ledger, &config);
    assert!(
        started.handle.is_none(),
        "the failing credential command must stop the start"
    );
    assert_eq!(config.shared_budget.gateway_run(), GatewayRun::Stopped);

    let task = preflight(&config, &mut ledger, "no-gateway-session");
    assert_eq!(
        active_required_work(&ledger, task),
        1,
        "nothing else holds the work envelope while the gateway is down, so exactly one active \
         RequiredWork reservation is written"
    );
}

#[test]
fn a_gateway_that_started_replaces_the_plan_level_reservation_with_per_request_ones() {
    // `free_addr()` releases its port before the gateway binds it, so another process can in theory
    // take it first; retry with a fresh port rather than let that race fail the test.
    let mut attempt = 0;
    let (config, mut ledger, started) = loop {
        attempt += 1;
        let dir = retained_dir();
        let config = config(&dir, credential_command("printf 'fake-test-credential'"));
        let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
        let started = libra_governor_daemon::begin_gateway(&mut ledger, &config);
        if started.handle.is_some() || attempt >= 5 {
            break (config, ledger, started);
        }
    };
    assert!(
        started.handle.is_some(),
        "the gateway started (after {attempt} attempt(s))"
    );
    assert_ne!(config.shared_budget.gateway_run(), GatewayRun::Stopped);

    let task = preflight(&config, &mut ledger, "gateway-session");
    assert_eq!(
        active_required_work(&ledger, task),
        0,
        "a running gateway reserves per request, so no plan-level envelope is written"
    );
    drop(started);
}

#[test]
fn a_configured_gateway_that_was_never_started_is_not_treated_as_running() {
    let dir = retained_dir();
    let config = config(&dir, credential_command("printf 'fake-test-credential'"));
    let mut ledger = LedgerStore::open(&config.ledger_path).unwrap();
    // begin_gateway is deliberately NOT called: configured, not running.
    let task = preflight(&config, &mut ledger, "unstarted-session");
    assert_eq!(active_required_work(&ledger, task), 1);
}
