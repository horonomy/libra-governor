//! HORO-3139 / LG01-T01: the REAL daemon (`serve_with_ticks` over a real Unix socket) delivers a
//! closed task's metadata record through the REAL sync client to a loopback fake ingest, clears the
//! outbox, and its sync thread is torn down with the accept loop. Only the remote ingest is a double.
//!
//! The only sockets are the daemon's Unix socket and a `127.0.0.1` listener owned by the test. All
//! files live in a retained (never deleted) temporary directory.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libra_governor_daemon::sync_tick::{self, SyncTickConfig};
use libra_governor_domain::{
    CompletionContract, CompletionCriterion, ExecutionOutcome, ExecutionPlan, ExecutionReceipt,
    ResourceAmount, TaskIdentity,
};
use libra_governor_ledger::{LedgerStore, SyncApproval};
use time::OffsetDateTime;
use uuid::Uuid;

const TOKEN: &str = "tok-synthetic-sync-credential-0123456789";
const SYNC_PERIOD: Duration = Duration::from_millis(50);
const WAIT: Duration = Duration::from_secs(20);

/// One request the fake ingest saw.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Vec<u8>,
}

/// Loopback ingest: answers every batch with `accepted` for each record. Stops when dropped.
struct FakeIngest {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeIngest {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (log, flag) = (Arc::clone(&seen), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((sock, _)) => {
                        let _ = answer(sock, &log);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            port,
            seen,
            stop,
            thread: Some(thread),
        }
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl Drop for FakeIngest {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn answer(sock: TcpStream, log: &Mutex<Vec<Seen>>) -> std::io::Result<()> {
    sock.set_nonblocking(false)?;
    sock.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(sock.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut parts = first.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_string(),
        parts.next().unwrap_or("").to_string(),
    );
    let (mut length, mut authorization) = (0usize, None);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end().to_string();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = v.trim().parse().unwrap_or(0),
                "authorization" => authorization = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let envelope: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    let count = envelope["records"].as_array().map_or(0, Vec::len);
    let results: Vec<String> = (0..count)
        .map(|i| format!(r#"{{"index":{i},"record_id":null,"status":"accepted","reason":null}}"#))
        .collect();
    let reply = format!(
        r#"{{"batch_id":{},"results":[{}]}}"#,
        envelope["batch_id"],
        results.join(",")
    );
    log.lock().unwrap().push(Seen {
        method,
        path,
        authorization,
        body,
    });
    let mut sock = sock;
    write!(
        sock,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    )?;
    sock.flush()
}

struct Running {
    dir: PathBuf,
    socket: PathBuf,
    ledger: PathBuf,
    log: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// A client speaking a newer protocol makes the real accept loop return (the same exit path
    /// the upgrade self-heal uses), which drops every tick handle.
    fn stop_and_join(&mut self) {
        let stream = UnixStream::connect(&self.socket).unwrap();
        let newer = libra_governor_protocol::RequestEnvelope {
            protocol_version: libra_governor_protocol::PROTOCOL_VERSION + 1,
            request: libra_governor_protocol::Request::Status,
        };
        libra_governor_protocol::wire::write_message(&stream, &newer).unwrap();
        let _: libra_governor_protocol::ResponseEnvelope =
            libra_governor_protocol::wire::read_message(BufReader::new(&stream)).unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

fn pending(ledger: &Path) -> u64 {
    let conn =
        rusqlite::Connection::open_with_flags(ledger, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    conn.query_row("SELECT COUNT(*) FROM sync_outbox", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap() as u64
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Enrolled and approved ledger with one closed task (one record queued), credential file 0600.
fn prepare(dir: &Path, ingest_port: u16) -> (PathBuf, PathBuf, PathBuf) {
    let ledger_path = dir.join("ledger.sqlite3");
    let mut store = LedgerStore::open(&ledger_path).unwrap();
    // A fresh random salt, as an enrolment uses in production (not a hard-coded value).
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let salt: [u8; 32] = std::array::from_fn(|i| {
        if i < 16 {
            first.as_bytes()[i]
        } else {
            second.as_bytes()[i - 16]
        }
    });
    store
        .sync_enroll(
            Uuid::new_v4(),
            salt,
            &format!("http://127.0.0.1:{ingest_port}"),
            false,
        )
        .unwrap();
    store
        .sync_approve(
            &libra_governor_domain::sync_record::field_set_digest(),
            &SyncApproval {
                local_pool_id: "metered:local-budget/monthly".into(),
                canonical_policy: b"{}".to_vec(),
                member_alias: None,
                pricing_version: "p".into(),
            },
        )
        .unwrap();
    let t0 = OffsetDateTime::UNIX_EPOCH;
    let id = TaskIdentity::new(None);
    store.insert_task(&id, t0).unwrap();
    let contract = CompletionContract::first(vec![CompletionCriterion::required("c")]);
    store.insert_contract(id.id, &contract, t0).unwrap();
    let plan = ExecutionPlan::new(id.id, contract.revision, None, t0);
    store.insert_plan(&plan).unwrap();
    let receipt = ExecutionReceipt::new(
        id.id,
        contract.revision,
        plan.id,
        60,
        vec![ResourceAmount::Tokens(10)],
        ExecutionOutcome::Unknown,
        t0,
    )
    .with_provider(Some("claude-code".into()));
    store.insert_receipt(&receipt).unwrap();
    assert_eq!(
        store.sync_outbox_pending().unwrap(),
        1,
        "fixture must queue exactly one record"
    );
    drop(store);
    sync_tick::write_credential(&ledger_path, TOKEN).unwrap();
    (
        ledger_path.clone(),
        dir.join("d.sock"),
        dir.join("daemon.log"),
    )
}

fn start_daemon(
    dir: &Path,
    ledger: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    sync: SyncTickConfig,
) -> Running {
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
            libra_governor_daemon::shared_budget::SharedBudgetRuntime::load(dir),
        ),
    };
    let listener = UnixListener::bind(&socket).unwrap();
    let tick = libra_governor_daemon::enterprise_tick::TickConfig::default();
    let thread = std::thread::spawn(move || {
        libra_governor_daemon::serve_with_ticks(listener, &config, tick, sync).unwrap();
    });
    Running {
        dir: dir.to_path_buf(),
        socket,
        ledger,
        log,
        thread: Some(thread),
    }
}

fn loopback_sync(interval: Duration) -> SyncTickConfig {
    SyncTickConfig {
        interval,
        allow_loopback_dev: true,
    }
}

#[test]
fn the_real_daemon_delivers_one_record_clears_the_outbox_and_stops_its_sync_thread() {
    let dir = tempfile::tempdir().unwrap().keep();
    let ingest = FakeIngest::start();
    let (ledger, socket, log) = prepare(&dir, ingest.port);
    let mut daemon = start_daemon(&dir, ledger, socket, log, loopback_sync(SYNC_PERIOD));

    wait_for("the fake ingest to receive a batch", || ingest.count() >= 1);
    wait_for("the sync outbox to drain", || pending(&daemon.ledger) == 0);

    {
        let seen = ingest.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "exactly one batch for one queued record");
        let request = &seen[0];
        assert_eq!(
            (request.method.as_str(), request.path.as_str()),
            ("POST", "/v1/ingest/batches")
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some(&*format!("Bearer {TOKEN}"))
        );
        let envelope: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            envelope["records"].as_array().map(Vec::len),
            Some(1),
            "one record for the one task"
        );
        assert!(
            !String::from_utf8_lossy(&request.body).contains(TOKEN),
            "the credential must never be in the request body"
        );
    }

    daemon.stop_and_join();
    wait_for("the sync thread to log that it stopped", || {
        daemon.log_text().contains("sync: tick stopped")
    });
    assert!(
        !daemon.log_text().contains(TOKEN),
        "the log must not carry the credential"
    );

    // Teardown is real: with the daemon gone, nothing sends again even after many periods.
    let after = ingest.count();
    std::thread::sleep(SYNC_PERIOD * 10);
    assert_eq!(ingest.count(), after, "no request after the daemon stopped");
    assert_eq!(daemon.dir, dir);
}

#[test]
fn a_disabled_sync_period_never_starts_the_thread_so_nothing_is_sent() {
    let dir = tempfile::tempdir().unwrap().keep();
    let ingest = FakeIngest::start();
    let (ledger, socket, log) = prepare(&dir, ingest.port);
    let mut daemon = start_daemon(&dir, ledger, socket, log, loopback_sync(Duration::ZERO));

    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(
        ingest.count(),
        0,
        "a zero period means no tick thread, hence no delivery"
    );
    assert_eq!(pending(&daemon.ledger), 1, "the record stays queued");

    daemon.stop_and_join();
    assert!(
        !daemon.log_text().contains("sync: tick stopped"),
        "no thread was started, so none can stop"
    );
}

fn ask(
    socket: &Path,
    request: libra_governor_protocol::Request,
) -> libra_governor_protocol::Response {
    let stream = UnixStream::connect(socket).unwrap();
    let envelope = libra_governor_protocol::RequestEnvelope {
        protocol_version: libra_governor_protocol::PROTOCOL_VERSION,
        request,
    };
    libra_governor_protocol::wire::write_message(&stream, &envelope).unwrap();
    let reply: libra_governor_protocol::ResponseEnvelope =
        libra_governor_protocol::wire::read_message(BufReader::new(&stream)).unwrap();
    reply.response
}

/// An unreachable control plane must never change what the local governor does: the sync thread
/// fails and retries, the record stays queued, and the daemon keeps answering preflight and status.
#[test]
fn an_unreachable_control_plane_leaves_local_answers_unchanged_and_keeps_the_record_queued() {
    use libra_governor_protocol::{Request, Response};

    // A port nothing listens on: bind to learn a free port, then drop the listener.
    let closed_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let dir = tempfile::tempdir().unwrap().keep();
    let (ledger, socket, log) = prepare(&dir, closed_port);
    let mut daemon = start_daemon(&dir, ledger, socket, log, loopback_sync(SYNC_PERIOD));
    let preflight = |session: &str| Request::Preflight {
        task_hint: "fix the login bug".to_string(),
        cwd: dir.clone(),
        session_id: session.to_string(),
        agent_id: None,
        provider: None,
    };

    assert!(
        matches!(
            ask(&daemon.socket, preflight("before")),
            Response::Preflight(_)
        ),
        "preflight must answer before any failed sync attempt"
    );
    wait_for("a failed sync attempt to be logged", || {
        daemon.log_text().contains("sync: delivery will retry")
    });
    assert!(
        matches!(
            ask(&daemon.socket, preflight("during")),
            Response::Preflight(_)
        ),
        "preflight must still answer after the control plane was unreachable"
    );
    assert!(matches!(
        ask(&daemon.socket, Request::Status),
        Response::Status(_)
    ));
    assert_eq!(
        pending(&daemon.ledger),
        1,
        "an undelivered record stays queued, it is not dropped"
    );
    assert!(
        !daemon.log_text().contains(TOKEN),
        "the failure path must not log the credential"
    );
    daemon.stop_and_join();
}
