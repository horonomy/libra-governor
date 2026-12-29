//! HORO-3139 LG01-T03 (end-to-end half): the `extensions` block of `config.json`
//! reaches the daemon that `libra-governor hook user-prompt-submit` starts, and
//! each surface calls its own URL.
//!
//! The daemon-level tests build `DaemonConfig` by hand and the unit test pins
//! `resolve_extensions` field by field. Neither would notice if `daemon_cmd`
//! passed `None` for the extensions, or handed one surface's settings to
//! another, because both start below that wiring. This test starts above it:
//! real binary, real auto-spawned daemon, a `config.json` on disk, and a local
//! HTTP server that records which path each request arrived on.
//!
//! Not covered here: the policy webhook. It is consulted only for an admission
//! that needs approval, and no hook run reaches one from a cold ledger without
//! the capacity pressure `extension_integration.rs` builds by hand; its
//! reject-means-deny behaviour stays pinned there. This test asserts only that
//! the webhook is not called for a plain admit.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod support;

#[derive(Clone)]
struct Recorded {
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// A bare HTTP/1.1 server on loopback that records every request and answers
/// 200 with the minimal extension reply. No dependency beyond `std`.
struct FakeServer {
    port: u16,
    received: Arc<Mutex<Vec<Recorded>>>,
}

impl FakeServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || serve_one(stream, &sink));
            }
        });
        Self { port, received }
    }

    fn paths(&self) -> Vec<String> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.path.clone())
            .collect()
    }

    fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == path)
            .cloned()
            .collect()
    }
}

fn serve_one(stream: TcpStream, sink: &Mutex<Vec<Recorded>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    sink.lock().unwrap().push(Recorded {
        path,
        headers,
        body,
    });

    let reply = br#"{"schema_version":"libra.extension.v1"}"#;
    let mut stream = stream;
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    let _ = stream.write_all(reply);
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn surface(port: u16, path: &str, secret: &str) -> serde_json::Value {
    serde_json::json!({
        "url": format!("http://127.0.0.1:{port}{path}"),
        "timeout_ms": 700,
        "secret_command": "/bin/sh",
        "secret_args": ["-c", format!("printf '{secret}'")],
    })
}

#[test]
fn each_extensions_surface_in_config_json_calls_its_own_url_from_the_real_hook() {
    let state = support::DaemonState::new();
    let home = tempfile::tempdir().expect("home");
    let server = FakeServer::start();

    let config = serde_json::json!({
        "policy": {"preset": "balanced"},
        "extensions": {
            "business_context_provider": surface(server.port, "/business-context", "sk-bcp-marker"),
            "policy_webhook": surface(server.port, "/policy-webhook", "sk-webhook-marker"),
            "events": {
                "url": format!("http://127.0.0.1:{}/events", server.port),
                "timeout_ms": 700,
                "max_attempts": 1,
                "kinds": ["admission"],
                "secret_command": "/bin/sh",
                "secret_args": ["-c", "printf 'sk-events-marker'"],
            },
        },
    });
    std::fs::write(state.path().join("config.json"), config.to_string()).expect("write config");

    let payload = serde_json::json!({
        "session_id": "extensions-config-e2e",
        "cwd": state.path(),
        "prompt": "fix the login bug",
    })
    .to_string();
    let mut hook = Command::new(env!("CARGO_BIN_EXE_libra-governor"))
        .args(["hook", "user-prompt-submit"])
        .env("LIBRA_GOVERNOR_STATE_DIR", state.path())
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hook");
    hook.stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    assert!(hook.wait().unwrap().success(), "the hook must succeed");

    // Each surface that fires reaches its own path.
    wait_for("the business context request", || {
        !server.requests_to("/business-context").is_empty()
    });
    wait_for("the admission event", || {
        !server.requests_to("/events").is_empty()
    });

    let context = &server.requests_to("/business-context")[0];
    assert!(
        context.headers.contains_key("x-libra-signature"),
        "the business context request must be signed"
    );
    let event = &server.requests_to("/events")[0];
    assert!(
        event.headers.contains_key("x-libra-signature"),
        "the event delivery must be signed"
    );
    assert!(
        event.body.windows(9).any(|w| w == b"admission"),
        "the events path must receive the admission event, not another surface's request"
    );
    assert!(
        !context.body.windows(9).any(|w| w == b"admission"),
        "the business context path must not receive an event"
    );

    // A secret is read to sign with and never sent.
    for request in server.received.lock().unwrap().iter() {
        let body = String::from_utf8_lossy(&request.body);
        for marker in ["sk-bcp-marker", "sk-webhook-marker", "sk-events-marker"] {
            assert!(
                !body.contains(marker),
                "{} carried a secret in its body",
                request.path
            );
        }
    }

    // A plain admit never needs approval, so the webhook is not consulted.
    assert!(
        server.requests_to("/policy-webhook").is_empty(),
        "the policy webhook was called for an admission that needed no approval: {:?}",
        server.paths()
    );

    // The daemon accepted the block rather than falling back with it disabled.
    let log = std::fs::read_to_string(state.path().join("daemon.log")).unwrap_or_default();
    assert!(
        !log.contains("extensions disabled"),
        "the daemon rejected the extensions block: {log}"
    );
}
