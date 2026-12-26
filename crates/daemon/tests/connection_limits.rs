//! HORO-3139 / LG01-T09: one stalled, silent or oversized client must not stop the real accept loop
//! from serving the next session. Real `serve_with_limits` over a real Unix socket; the limits are
//! injected short so the test is fast and deterministic (the production defaults are 10 s / 4 MiB).
//!
//! Files live in a retained (never deleted) temporary directory.

use std::io::{BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use libra_governor_daemon::ConnectionLimits;
use libra_governor_protocol::{Request, RequestEnvelope, Response, ResponseEnvelope};

const IO_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_REQUEST: u64 = 4096;
/// Generous bound for "answered promptly": many times the injected timeout, far below a hang.
const PROMPT: Duration = Duration::from_secs(5);

struct Running {
    ledger: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn start() -> Running {
    let dir = tempfile::tempdir().unwrap().keep();
    let (socket, log, ledger) = (
        dir.join("d.sock"),
        dir.join("daemon.log"),
        dir.join("ledger.sqlite3"),
    );
    let config = libra_governor_daemon::DaemonConfig {
        socket_path: socket.clone(),
        ledger_path: ledger.clone(),
        log_path: log.clone(),
        recon_budget: libra_governor_daemon::recon::ReconBudget::default(),
        replan_hysteresis: libra_governor_domain::ReplanHysteresisConfig::default(),
        policy: libra_governor_daemon::default_admission_policy(),
        lifetime_scope: libra_governor_domain::LifetimeScope::LifetimeBounded,
        reservation_ttl_secs: 900,
        gateway: None,
        gateway_stats: Arc::new(Default::default()),
        gateway_session_header: libra_governor_gateway::proxy::DEFAULT_SESSION_HEADER.to_string(),
        extensions: None,
        extension_runtime: std::sync::OnceLock::new(),
        outcome_authority: None,
        progressive_interval_secs: libra_governor_daemon::DEFAULT_PROGRESSIVE_INTERVAL_SECS,
        launch_gate: None,
        shared_budget: Arc::new(
            libra_governor_daemon::shared_budget::SharedBudgetRuntime::load(&dir),
        ),
    };
    let listener = UnixListener::bind(&socket).unwrap();
    let limits = ConnectionLimits {
        io_timeout: IO_TIMEOUT,
        max_request_bytes: MAX_REQUEST,
    };
    let thread = std::thread::spawn(move || {
        libra_governor_daemon::serve_with_limits(
            listener,
            &config,
            libra_governor_daemon::enterprise_tick::TickConfig::default(),
            // A zero period starts no sync thread: this test is about the accept loop only.
            libra_governor_daemon::sync_tick::SyncTickConfig {
                interval: Duration::ZERO,
                allow_loopback_dev: false,
            },
            limits,
        )
        .unwrap();
    });
    Running {
        ledger,
        socket,
        log,
        thread: Some(thread),
    }
}

impl Running {
    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(PROMPT)).unwrap();
        stream.set_write_timeout(Some(PROMPT)).unwrap();
        stream
    }

    fn status(&self) -> (ResponseEnvelope, Duration) {
        let started = Instant::now();
        let stream = self.connect();
        let envelope = RequestEnvelope {
            protocol_version: libra_governor_protocol::PROTOCOL_VERSION,
            request: Request::Status,
        };
        libra_governor_protocol::wire::write_message(&stream, &envelope).unwrap();
        let reply = libra_governor_protocol::wire::read_message(BufReader::new(&stream))
            .expect("a Status reply");
        (reply, started.elapsed())
    }

    fn stop(&mut self) {
        let stream = self.connect();
        let newer = RequestEnvelope {
            protocol_version: libra_governor_protocol::PROTOCOL_VERSION + 1,
            request: Request::Status,
        };
        libra_governor_protocol::wire::write_message(&stream, &newer).unwrap();
        let _: ResponseEnvelope =
            libra_governor_protocol::wire::read_message(BufReader::new(&stream)).unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

fn is_status_ok(reply: &ResponseEnvelope) -> bool {
    !matches!(reply.response, Response::Error { .. })
}

#[test]
fn a_silent_connection_does_not_block_the_next_session_beyond_the_deadline() {
    let mut daemon = start();
    let silent = daemon.connect(); // connects, never writes, stays open for the whole check
    let (reply, took) = daemon.status();
    assert!(
        is_status_ok(&reply),
        "Status must still be answered: {reply:?}"
    );
    assert!(
        took >= Duration::from_millis(250),
        "the silent peer was served first, so waiting is expected: {took:?}"
    );
    assert!(
        took < PROMPT,
        "but only up to the read deadline, not forever: {took:?}"
    );
    drop(silent);
    assert!(daemon.status().1 < PROMPT);
    daemon.stop();
}

#[test]
fn an_oversized_request_is_refused_even_when_it_is_valid_json_and_the_next_status_is_answered() {
    let mut daemon = start();
    let mut big = daemon.connect();
    // A well-formed Status request padded with whitespace to four times the cap, newline-terminated:
    // only the size cap can make this malformed, so removing the cap makes this test red.
    let envelope = RequestEnvelope {
        protocol_version: libra_governor_protocol::PROTOCOL_VERSION,
        request: Request::Status,
    };
    let mut line = serde_json::to_string(&envelope).unwrap();
    line.push_str(&" ".repeat((MAX_REQUEST as usize) * 4));
    line.push('\n');
    // The daemon cuts the request at the cap, replies and closes while the client is still writing:
    // a broken pipe here is the expected consequence, not a failure.
    let _ = big.write_all(line.as_bytes());
    let refusal: ResponseEnvelope =
        libra_governor_protocol::wire::read_message(BufReader::new(&big)).expect("a refusal reply");
    assert!(
        matches!(&refusal.response, Response::Error { message } if message == "malformed request"),
        "an oversized line is answered as malformed: {refusal:?}"
    );
    drop(big);
    let (reply, took) = daemon.status();
    assert!(is_status_ok(&reply) && took < PROMPT);
    daemon.stop();
}

#[test]
fn a_client_that_trickles_one_byte_then_stalls_is_cut_off_at_the_deadline() {
    let mut daemon = start();
    let mut slow = daemon.connect();
    slow.write_all(b"{").unwrap(); // a partial line, then silence
    let (reply, took) = daemon.status();
    assert!(is_status_ok(&reply) && took < PROMPT, "{took:?}");
    drop(slow);
    let log = std::fs::read_to_string(&daemon.log).unwrap_or_default();
    assert!(
        log.contains("malformed request"),
        "the stalled partial request is logged as malformed: {log}"
    );
    daemon.stop();
}

#[test]
fn a_client_trickling_a_byte_inside_every_timeout_is_still_cut_off_by_the_total_deadline() {
    let mut daemon = start();
    let mut slow = daemon.connect();
    // One byte every 100 ms: always inside the 300 ms per-call window, so only a TOTAL deadline stops
    // it. It would keep going for ~6 s; the next session must be answered long before that.
    let trickler = std::thread::spawn(move || {
        for _ in 0..60 {
            if slow.write_all(b" ").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    std::thread::sleep(Duration::from_millis(150)); // let the daemon start reading the trickle
    let (reply, took) = daemon.status();
    assert!(is_status_ok(&reply), "{reply:?}");
    assert!(
        took < Duration::from_millis(2500),
        "the trickler must be cut at the deadline, not held to its 6 s: {took:?}"
    );
    trickler.join().unwrap();
    daemon.stop();
}

#[test]
fn an_event_written_by_a_client_that_closed_before_the_daemon_got_to_it_is_still_recorded() {
    use libra_governor_ledger::LedgerStore;
    let mut daemon = start();
    let silent = daemon.connect(); // keeps the serial accept loop busy until its deadline
    {
        let closed = daemon.connect();
        let event = RequestEnvelope {
            protocol_version: libra_governor_protocol::PROTOCOL_VERSION,
            request: Request::ToolInvoked {
                session_id: "sess-closed-peer".into(),
                tool_name: "Bash".into(),
                agent_id: None,
                provider: None,
            },
        };
        libra_governor_protocol::wire::write_message(&closed, &event).unwrap();
    } // fire-and-forget: the client is gone before the daemon accepts this connection
    let (reply, _) = daemon.status(); // answered only after the closed-peer connection was handled
    assert!(is_status_ok(&reply));
    drop(silent);
    daemon.stop();
    let ledger = LedgerStore::open(&daemon.ledger).unwrap();
    assert_eq!(
        ledger
            .tool_call_count_for_session("sess-closed-peer")
            .unwrap(),
        1,
        "a closed peer's buffered ToolInvoked must still be counted"
    );
}
