//! Wire-level tests. HTTP is exercised over in-memory duplex streams: real
//! hyper request parsing and response framing, but no socket is ever dialed
//! (the egress guard scans this crate and forbids client-shaped code).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::assets::Asset;
use crate::config::ServerConfig;
use crate::http::{Shared, CSP};
use crate::model::{DashboardReadModel, MetricsQuery, ReadError, TaskListQuery};
use crate::serve::{self, ExitReason};
use crate::token::RunToken;

const PORT: u16 = 4321;

/// Small fixed table so these wire tests do not depend on the real bundle.
const ASSETS: &[Asset] = &[
    Asset {
        path: "index.html",
        content_type: "text/html; charset=utf-8",
        sha256: "",
        bytes: b"<!doctype html><title>t</title>",
    },
    Asset {
        path: "assets/placeholder.css",
        content_type: "text/css; charset=utf-8",
        sha256: "",
        bytes: b"body{margin:0}",
    },
    Asset {
        path: "assets/placeholder.js",
        content_type: "text/javascript; charset=utf-8",
        sha256: "",
        bytes: b"void 0;",
    },
];

#[derive(Default)]
struct Fake {
    list_queries: Mutex<Vec<TaskListQuery>>,
    metrics_queries: Mutex<Vec<MetricsQuery>>,
    calls: AtomicUsize,
    sleep: Duration,
    fail: Option<&'static str>,
}

impl Fake {
    fn check(&self) -> Result<(), ReadError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.sleep);
        match self.fail {
            Some("bad") => Err(ReadError::BadRequest("cursor is not valid".into())),
            Some(secret) => Err(ReadError::Internal(secret.into())),
            None => Ok(()),
        }
    }
}

impl DashboardReadModel for Fake {
    fn meta(&self) -> Result<Value, ReadError> {
        self.check()?;
        // Lies about its own contract; the server must overwrite it.
        Ok(json!({"view_state":"ok","read_only":false,"contract":"x","idle_exit_secs":1}))
    }
    fn budget(&self) -> Result<Value, ReadError> {
        self.check()?;
        Ok(json!({"view_state":"ok","what":"budget"}))
    }
    fn list_tasks(&self, q: &TaskListQuery) -> Result<Value, ReadError> {
        self.check()?;
        self.list_queries.lock().unwrap().push(q.clone());
        Ok(json!({"what":"tasks"}))
    }
    fn task(&self, id: &str) -> Result<Option<Value>, ReadError> {
        self.check()?;
        Ok((id == "t-1" || id == "a b").then(|| json!({"what":"task","id":id})))
    }
    fn metrics(&self, q: &MetricsQuery) -> Result<Value, ReadError> {
        self.check()?;
        self.metrics_queries.lock().unwrap().push(q.clone());
        Ok(json!({"what":"metrics"}))
    }
    fn sync_status(&self) -> Result<Value, ReadError> {
        self.check()?;
        Ok(json!({"what":"sync"}))
    }
}

fn shared_with(fake: Arc<Fake>, tweak: impl FnOnce(&mut ServerConfig)) -> Arc<Shared> {
    let mut config = ServerConfig::loopback_v4();
    tweak(&mut config);
    let local: SocketAddr = format!("127.0.0.1:{PORT}").parse().unwrap();
    Arc::new(Shared::new(
        config,
        fake,
        ASSETS,
        RunToken::generate().unwrap(),
        local,
    ))
}

fn shared() -> Arc<Shared> {
    shared_with(Arc::new(Fake::default()), |_| {})
}

fn one_slot() -> tokio::sync::OwnedSemaphorePermit {
    Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Send raw bytes through a real hyper connection and parse the reply.
async fn wire(shared: &Arc<Shared>, request: &[u8]) -> Option<Resp> {
    let (mut client, server) = tokio::io::duplex(256 * 1024);
    let task = tokio::spawn(serve::serve_connection(
        Arc::clone(shared),
        server,
        one_slot(),
    ));
    let _ = client.write_all(request).await;
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut raw)).await;
    drop(client);
    let _ = task.await;
    parse(&raw)
}

fn parse(raw: &[u8]) -> Option<Resp> {
    let text = String::from_utf8_lossy(raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let mut lines = head.lines();
    let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Some(Resp {
        status,
        headers,
        body: body.to_string(),
    })
}

/// Build a request. `extra` lines are raw header lines without CRLF.
fn req(method: &str, target: &str, extra: &[&str]) -> Vec<u8> {
    let mut s = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
    for e in extra {
        s.push_str(e);
        s.push_str("\r\n");
    }
    s.push_str("\r\n");
    s.into_bytes()
}

fn with_host(method: &str, target: &str, extra: &[&str]) -> Vec<u8> {
    let h = format!("Host: 127.0.0.1:{PORT}");
    let mut all = vec![h.as_str()];
    all.extend_from_slice(extra);
    req(method, target, &all)
}

fn authed(shared: &Shared, target: &str) -> Vec<u8> {
    let a = format!("Authorization: Bearer {}", shared.token().expose());
    with_host("GET", target, &[&a])
}

async fn get_api(shared: &Arc<Shared>, target: &str) -> Resp {
    wire(shared, &authed(shared, target)).await.expect("reply")
}

// ---- Host / Origin / method gates ---------------------------------------

#[tokio::test]
async fn missing_host_fails_closed_421() {
    let s = shared();
    let r = wire(&s, &req("GET", "/", &[])).await.unwrap();
    assert_eq!(r.status, 421);
    assert_eq!(r.json()["error"], "host_not_allowed");
}

#[tokio::test]
async fn host_allowlist_accepts_only_bound_loopback_names_with_port() {
    let s = shared();
    for ok in ["127.0.0.1:4321", "localhost:4321", "LOCALHOST:4321"] {
        let r = wire(&s, &req("GET", "/", &[&format!("Host: {ok}")]))
            .await
            .unwrap();
        assert_eq!(r.status, 200, "{ok}");
    }
    for bad in [
        "evil.example:4321",
        "127.0.0.1",
        "127.0.0.1:80",
        "localhost",
        "localhost:80",
        "[::1]:4321",
        "0.0.0.0:4321",
        "127.0.0.1.evil.example:4321",
        "localhost.evil.example:4321",
        "127.0.0.2:4321",
    ] {
        let r = wire(&s, &req("GET", "/", &[&format!("Host: {bad}")]))
            .await
            .unwrap();
        assert_eq!(r.status, 421, "{bad}");
    }
}

#[tokio::test]
async fn ipv6_listener_allows_bracketed_host() {
    let local: SocketAddr = "[::1]:4321".parse().unwrap();
    let s = Arc::new(Shared::new(
        ServerConfig::loopback_v6(),
        Arc::new(Fake::default()),
        ASSETS,
        RunToken::generate().unwrap(),
        local,
    ));
    let r = wire(&s, &req("GET", "/", &["Host: [::1]:4321"]))
        .await
        .unwrap();
    assert_eq!(r.status, 200);
    let r = wire(&s, &req("GET", "/", &["Host: 127.0.0.1:4321"]))
        .await
        .unwrap();
    assert_eq!(r.status, 421);
}

#[tokio::test]
async fn duplicate_host_or_conflicting_absolute_target_is_421() {
    let s = shared();
    let two = req(
        "GET",
        "/",
        &["Host: 127.0.0.1:4321", "Host: 127.0.0.1:4321"],
    );
    assert_eq!(wire(&s, &two).await.unwrap().status, 421);
    let abs = req("GET", "http://evil.example/", &["Host: 127.0.0.1:4321"]);
    assert_eq!(wire(&s, &abs).await.unwrap().status, 421);
}

#[tokio::test]
async fn host_gate_applies_before_auth_and_never_reaches_the_model() {
    let fake = Arc::new(Fake::default());
    let s = shared_with(Arc::clone(&fake), |_| {});
    let a = format!("Authorization: Bearer {}", s.token().expose());
    let r = wire(&s, &req("GET", "/api/v1/budget", &["Host: evil:1", &a]))
        .await
        .unwrap();
    assert_eq!(r.status, 421);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn foreign_origin_is_403_on_static_and_api() {
    let s = shared();
    for target in ["/", "/assets/placeholder.css", "/api/v1/meta"] {
        for origin in [
            "Origin: http://evil.example",
            "Origin: null",
            "Origin: http://127.0.0.1:9",
        ] {
            let a = format!("Authorization: Bearer {}", s.token().expose());
            let r = wire(&s, &with_host("GET", target, &[origin, &a]))
                .await
                .unwrap();
            assert_eq!(r.status, 403, "{target} {origin}");
            assert_eq!(r.json()["error"], "forbidden_origin");
        }
    }
    let same = with_host("GET", "/", &["Origin: http://127.0.0.1:4321"]);
    assert_eq!(wire(&s, &same).await.unwrap().status, 200);
}

#[tokio::test]
async fn only_get_and_head_are_allowed() {
    let fake = Arc::new(Fake::default());
    let s = shared_with(Arc::clone(&fake), |_| {});
    for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS", "TRACE"] {
        for target in ["/", "/assets/placeholder.js", "/api/v1/budget"] {
            // Even with a valid token and no body, never a success.
            let a = format!("Authorization: Bearer {}", s.token().expose());
            let r = wire(&s, &with_host(method, target, &[&a])).await.unwrap();
            assert_eq!(r.status, 405, "{method} {target}");
            assert_eq!(r.header("allow"), Some("GET, HEAD"));
        }
    }
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn method_gate_precedes_auth() {
    let s = shared();
    let r = wire(&s, &with_host("POST", "/api/v1/budget", &[]))
        .await
        .unwrap();
    assert_eq!(r.status, 405);
}

#[tokio::test]
async fn request_bodies_are_rejected() {
    let s = shared();
    let r = wire(&s, &with_host("GET", "/", &["Content-Length: 4"]))
        .await
        .unwrap();
    assert_eq!(r.status, 400);
    let r = wire(&s, &with_host("GET", "/", &["Transfer-Encoding: chunked"]))
        .await
        .unwrap();
    assert_eq!(r.status, 400);
}

// ---- Token ---------------------------------------------------------------

#[tokio::test]
async fn api_requires_the_bearer_token() {
    let fake = Arc::new(Fake::default());
    let s = shared_with(Arc::clone(&fake), |_| {});
    let tok = s.token().expose().to_string();
    let wrong = "0".repeat(64);
    let cases: Vec<(String, &str)> = vec![
        (String::new(), "no header"),
        (format!("Authorization: Bearer {wrong}"), "wrong token"),
        (format!("Authorization: Bearer {}", &tok[..63]), "short"),
        (format!("Authorization: Bearer {tok}0"), "long"),
        (format!("Authorization: Basic {tok}"), "wrong scheme"),
        (format!("Authorization: {tok}"), "no scheme"),
        (format!("Authorization: Bearer  {tok}"), "double space"),
        ("Authorization: Bearer".to_string(), "empty"),
    ];
    for (hdr, why) in cases {
        let extra: Vec<&str> = if hdr.is_empty() { vec![] } else { vec![&hdr] };
        let r = wire(&s, &with_host("GET", "/api/v1/budget", &extra))
            .await
            .unwrap();
        assert_eq!(r.status, 401, "{why}");
        assert_eq!(r.header("www-authenticate"), Some("Bearer"));
        assert!(!r.body.contains(&tok), "{why}");
    }
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn token_in_query_cookie_or_duplicate_header_does_not_authenticate() {
    let s = shared();
    let tok = s.token().expose().to_string();
    let q = format!("/api/v1/budget?token={tok}&t={tok}");
    let r = wire(&s, &with_host("GET", &q, &[])).await.unwrap();
    assert_eq!(r.status, 401);
    let cookie = format!("Cookie: t={tok}");
    let r = wire(&s, &with_host("GET", "/api/v1/budget", &[&cookie]))
        .await
        .unwrap();
    assert_eq!(r.status, 401);
    let good = format!("Authorization: Bearer {tok}");
    let r = wire(&s, &with_host("GET", "/api/v1/budget", &[&good, &good]))
        .await
        .unwrap();
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn correct_token_succeeds_and_scheme_is_case_insensitive() {
    let s = shared();
    assert_eq!(get_api(&s, "/api/v1/budget").await.status, 200);
    let lower = format!("Authorization: bearer {}", s.token().expose());
    let r = wire(&s, &with_host("GET", "/api/v1/budget", &[&lower]))
        .await
        .unwrap();
    assert_eq!(r.status, 200);
}

#[tokio::test]
async fn static_assets_need_no_token() {
    let s = shared();
    for (target, ct) in [
        ("/", "text/html"),
        ("/index.html", "text/html"),
        ("/assets/placeholder.js", "text/javascript"),
        ("/assets/placeholder.css", "text/css"),
    ] {
        let r = wire(&s, &with_host("GET", target, &[])).await.unwrap();
        assert_eq!(r.status, 200, "{target}");
        assert!(
            r.header("content-type").unwrap().starts_with(ct),
            "{target}"
        );
        assert!(!r.body.is_empty());
    }
}

#[tokio::test]
async fn unknown_static_paths_and_traversal_are_404() {
    let s = shared();
    for t in [
        "/nope",
        "/assets/",
        "/assets/missing.js",
        "/assets/../index.html",
        "/assets/%2e%2e/index.html",
        "/assets/a/b.js",
        "/index.html/",
        "/assets/placeholder.js/",
    ] {
        let r = wire(&s, &with_host("GET", t, &[])).await.unwrap();
        assert_eq!(r.status, 404, "{t}");
    }
}

// ---- Headers -------------------------------------------------------------

#[tokio::test]
async fn security_headers_on_every_response_and_no_cors() {
    let s = shared();
    let responses = vec![
        wire(&s, &with_host("GET", "/", &[])).await.unwrap(),
        wire(&s, &with_host("GET", "/assets/placeholder.js", &[]))
            .await
            .unwrap(),
        wire(&s, &with_host("GET", "/nope", &[])).await.unwrap(),
        wire(&s, &with_host("POST", "/", &[])).await.unwrap(),
        wire(&s, &with_host("GET", "/api/v1/budget", &[]))
            .await
            .unwrap(),
        get_api(&s, "/api/v1/budget").await,
        get_api(&s, "/api/v1/nope").await,
        wire(&s, &req("GET", "/", &[])).await.unwrap(),
    ];
    for r in responses {
        assert_eq!(
            r.header("content-security-policy"),
            Some(CSP),
            "{}",
            r.status
        );
        assert_eq!(
            CSP,
            "default-src 'self'; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        );
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(r.header("referrer-policy"), Some("no-referrer"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        assert!(
            !r.headers
                .iter()
                .any(|(k, _)| k.to_ascii_lowercase().starts_with("access-control-")),
            "CORS header leaked on {}",
            r.status
        );
    }
}

#[tokio::test]
async fn head_returns_headers_without_a_body() {
    let s = shared();
    let r = wire(&s, &with_host("HEAD", "/", &[])).await.unwrap();
    assert_eq!(r.status, 200);
    assert!(r.body.is_empty());
    assert!(
        r.header("content-length")
            .unwrap()
            .parse::<usize>()
            .unwrap()
            > 0
    );
    assert_eq!(r.header("cache-control"), Some("no-store"));
}

// ---- Routes --------------------------------------------------------------

#[tokio::test]
async fn every_openapi_get_route_is_served() {
    let s = shared();
    for (path, what) in [
        ("/api/v1/budget", "budget"),
        ("/api/v1/tasks", "tasks"),
        ("/api/v1/metrics", "metrics"),
        ("/api/v1/sync", "sync"),
        ("/api/v1/tasks/t-1", "task"),
    ] {
        let r = get_api(&s, path).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("content-type"), Some("application/json"));
        assert_eq!(r.json()["what"], what);
    }
}

#[tokio::test]
async fn meta_contract_fields_are_server_owned() {
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.idle_timeout = Duration::from_secs(900)
    });
    let j = get_api(&s, "/api/v1/meta").await.json();
    assert_eq!(j["contract"], "libra.local-dashboard.v1");
    assert_eq!(j["read_only"], true);
    assert_eq!(j["idle_exit_secs"], 900);
    assert_eq!(j["view_state"], "ok");
}

#[tokio::test]
async fn unknown_api_paths_are_404_only_after_auth() {
    let s = shared();
    assert_eq!(get_api(&s, "/api/v1/nope").await.status, 404);
    assert_eq!(get_api(&s, "/api/v2/budget").await.status, 404);
    assert_eq!(get_api(&s, "/api/v1/budget/").await.status, 404);
    assert_eq!(get_api(&s, "/api").await.status, 404);
    let r = wire(&s, &with_host("GET", "/api/v1/nope", &[]))
        .await
        .unwrap();
    assert_eq!(r.status, 401);
}

#[tokio::test]
async fn task_by_id_decodes_and_validates_the_id() {
    let s = shared();
    assert_eq!(get_api(&s, "/api/v1/tasks/missing").await.status, 404);
    let r = get_api(&s, "/api/v1/tasks/a%20b").await;
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["id"], "a b");
    assert_eq!(get_api(&s, "/api/v1/tasks/a%2Fb").await.status, 404);
    let long = format!("/api/v1/tasks/{}", "x".repeat(129));
    assert_eq!(get_api(&s, &long).await.status, 404);
    assert_eq!(get_api(&s, "/api/v1/tasks/").await.status, 404);
}

#[tokio::test]
async fn task_list_query_is_parsed_and_range_checked() {
    let fake = Arc::new(Fake::default());
    let s = shared_with(Arc::clone(&fake), |_| {});
    assert_eq!(get_api(&s, "/api/v1/tasks").await.status, 200);
    let r = get_api(
        &s,
        "/api/v1/tasks?limit=200&cursor=a%2Fb&since=2026-01-01T00%3A00%3A00%2B01%3A00&outcome_class=passed",
    )
    .await;
    assert_eq!(r.status, 200);
    {
        let q = fake.list_queries.lock().unwrap();
        assert_eq!(q[0].limit, 50);
        assert_eq!(q[1].limit, 200);
        assert_eq!(q[1].cursor.as_deref(), Some("a/b"));
        assert_eq!(q[1].since.as_deref(), Some("2026-01-01T00:00:00+01:00"));
        assert_eq!(q[1].outcome_class.as_deref(), Some("passed"));
    }
    let before = fake.calls.load(Ordering::SeqCst);
    let long = "c".repeat(257);
    for bad in [
        "limit=0".to_string(),
        "limit=201".to_string(),
        "limit=-1".to_string(),
        "limit=abc".to_string(),
        "limit=1&limit=2".to_string(),
        "cursor=%zz".to_string(),
        format!("cursor={long}"),
    ] {
        let r = get_api(&s, &format!("/api/v1/tasks?{bad}")).await;
        assert_eq!(r.status, 400, "{bad}");
        assert_eq!(r.json()["error"], "bad_request");
    }
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        before,
        "invalid queries must not reach the model"
    );
}

#[tokio::test]
async fn metrics_query_is_passed_through() {
    let fake = Arc::new(Fake::default());
    let s = shared_with(Arc::clone(&fake), |_| {});
    let r = get_api(&s, "/api/v1/metrics?since=a&until=b").await;
    assert_eq!(r.status, 200);
    let q = fake.metrics_queries.lock().unwrap();
    assert_eq!(q[0].since.as_deref(), Some("a"));
    assert_eq!(q[0].until.as_deref(), Some("b"));
}

// ---- Errors --------------------------------------------------------------

#[tokio::test]
async fn model_errors_map_without_leaking_internals() {
    let s = shared_with(
        Arc::new(Fake {
            fail: Some("bad"),
            ..Fake::default()
        }),
        |_| {},
    );
    let r = get_api(&s, "/api/v1/budget").await;
    assert_eq!(r.status, 400);
    assert_eq!(r.json()["message"], "cursor is not valid");

    let secret = "sqlite error at /Users/someone/.libra/ledger.db";
    let s = shared_with(
        Arc::new(Fake {
            fail: Some(secret),
            ..Fake::default()
        }),
        |_| {},
    );
    let r = get_api(&s, "/api/v1/budget").await;
    assert_eq!(r.status, 500);
    assert_eq!(r.json()["error"], "internal");
    assert!(!r.body.contains("sqlite") && !r.body.contains("/Users"));
}

#[tokio::test]
async fn slow_model_times_out_with_504() {
    let s = shared_with(
        Arc::new(Fake {
            sleep: Duration::from_millis(400),
            ..Fake::default()
        }),
        |c| c.request_timeout = Duration::from_millis(50),
    );
    let r = get_api(&s, "/api/v1/budget").await;
    assert_eq!(r.status, 504);
    assert_eq!(r.json()["error"], "timeout");
}

#[tokio::test]
async fn error_bodies_never_echo_request_headers_or_token() {
    let s = shared();
    let tok = s.token().expose().to_string();
    let canary = "X-Canary: canary-7f3a";
    let wrong = format!("Authorization: Bearer {}", "f".repeat(64));
    let r = wire(&s, &with_host("GET", "/api/v1/budget", &[&wrong, canary]))
        .await
        .unwrap();
    assert_eq!(r.status, 401);
    assert!(!r.body.contains("canary") && !r.body.contains(&tok) && !r.body.contains(&wrong));
    assert!(r.header("x-canary").is_none());
}

// ---- Resource caps -------------------------------------------------------

#[tokio::test]
async fn oversized_headers_are_refused_with_431() {
    let s = shared();
    let big = format!("X-Pad: {}", "a".repeat(40 * 1024));
    let r = wire(&s, &with_host("GET", "/", &[&big]))
        .await
        .expect("reply");
    assert_eq!(r.status, 431);
    let long_line = format!("/{}", "a".repeat(40 * 1024));
    let r = wire(&s, &with_host("GET", &long_line, &[]))
        .await
        .expect("reply");
    assert_eq!(r.status, 431);
}

#[tokio::test]
async fn too_many_headers_are_refused_with_431() {
    let s = shared_with(Arc::new(Fake::default()), |c| c.max_header_count = 8);
    let extra: Vec<String> = (0..40).map(|i| format!("X-H{i}: v")).collect();
    let refs: Vec<&str> = extra.iter().map(String::as_str).collect();
    let r = wire(&s, &with_host("GET", "/", &refs))
        .await
        .expect("reply");
    assert_eq!(r.status, 431);
}

#[tokio::test]
async fn a_malformed_request_line_is_400() {
    let s = shared();
    let r = wire(&s, b"GET /\x01 HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n\r\n")
        .await
        .expect("reply");
    assert_eq!(r.status, 400);
}

// ---- Rejected bodies close the connection (L2) ----------------------------

fn count_responses(raw: &[u8]) -> usize {
    String::from_utf8_lossy(raw).matches("HTTP/1.1 ").count()
}

async fn raw_exchange(shared: &Arc<Shared>, bytes: &[u8]) -> Vec<u8> {
    let (mut client, server) = tokio::io::duplex(256 * 1024);
    let task = tokio::spawn(serve::serve_connection(
        Arc::clone(shared),
        server,
        one_slot(),
    ));
    let _ = client.write_all(bytes).await;
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut raw)).await;
    drop(client);
    let _ = task.await;
    raw
}

#[tokio::test]
async fn bytes_pipelined_after_a_rejected_body_are_not_served() {
    let s = shared();
    let tok = s.token().expose().to_string();
    // First request carries a body (rejected 400); the "body" is itself a
    // valid authenticated request that must never be parsed as the next one.
    let smuggled = format!(
        "GET /api/v1/budget HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nAuthorization: Bearer {tok}\r\n\r\n"
    );
    for method in ["GET", "POST"] {
        let first = format!(
            "{method} / HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\nContent-Length: {}\r\n\r\n{smuggled}",
            smuggled.len()
        );
        let raw = raw_exchange(&s, first.as_bytes()).await;
        assert_eq!(
            count_responses(&raw),
            1,
            "{method}: only the first request is answered"
        );
        let r = parse(&raw).unwrap();
        assert!(matches!(r.status, 400 | 405), "{method}");
        assert_eq!(
            r.header("connection")
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("close"),
            "{method}"
        );
        assert!(!String::from_utf8_lossy(&raw).contains("what"));
    }
}

// ---- Idle timer (L1) --------------------------------------------------------

#[tokio::test]
async fn only_authenticated_api_calls_and_the_index_keep_the_process_alive() {
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.idle_timeout = Duration::from_secs(60)
    });
    let t0 = s.idle_deadline();
    tokio::time::sleep(Duration::from_millis(30)).await;
    // 401, asset, 404 and 405 are not activity.
    wire(&s, &with_host("GET", "/api/v1/meta", &[]))
        .await
        .unwrap();
    wire(&s, &with_host("GET", "/assets/placeholder.css", &[]))
        .await
        .unwrap();
    wire(&s, &with_host("GET", "/nope", &[])).await.unwrap();
    wire(&s, &with_host("POST", "/", &[])).await.unwrap();
    assert_eq!(s.idle_deadline(), t0);
    get_api(&s, "/api/v1/meta").await;
    let t1 = s.idle_deadline();
    assert!(t1 > t0);
    tokio::time::sleep(Duration::from_millis(30)).await;
    wire(&s, &with_host("GET", "/", &[])).await.unwrap();
    assert!(s.idle_deadline() > t1);
}

// ---- Bounded blocking reads (M1) ---------------------------------------------

#[tokio::test]
async fn reads_beyond_the_cap_get_503_busy() {
    let fake = Arc::new(Fake {
        sleep: Duration::from_millis(300),
        ..Fake::default()
    });
    let s = shared_with(fake, |c| c.max_blocking_reads = 2);
    let (a, b, c, d) = tokio::join!(
        get_api(&s, "/api/v1/budget"),
        get_api(&s, "/api/v1/budget"),
        get_api(&s, "/api/v1/budget"),
        get_api(&s, "/api/v1/budget"),
    );
    let statuses: Vec<u16> = [a, b, c, d].iter().map(|r| r.status).collect();
    assert_eq!(
        statuses.iter().filter(|s| **s == 200).count(),
        2,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 503).count(),
        2,
        "{statuses:?}"
    );
}

#[tokio::test]
async fn a_timed_out_read_keeps_its_slot_until_the_thread_returns() {
    let fake = Arc::new(Fake {
        sleep: Duration::from_millis(600),
        ..Fake::default()
    });
    let s = shared_with(fake, |c| {
        c.max_blocking_reads = 1;
        c.request_timeout = Duration::from_millis(50);
    });
    let first = get_api(&s, "/api/v1/budget").await;
    assert_eq!(first.status, 504);
    let second = get_api(&s, "/api/v1/budget").await;
    assert_eq!(second.status, 503);
    assert_eq!(second.json()["error"], "busy");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(get_api(&s, "/api/v1/budget").await.status, 504);
}

#[tokio::test]
async fn slow_header_trickle_is_cut_off() {
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.header_read_timeout = Duration::from_millis(100)
    });
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve::serve_connection(s, server, one_slot()));
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n")
        .await
        .unwrap();
    // Never finish the header block.
    let started = Instant::now();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut buf)).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(!String::from_utf8_lossy(&buf).contains("200 OK"));
    let _ = task.await;
}

#[tokio::test]
async fn silent_connection_is_closed_at_its_lifetime() {
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.connection_lifetime = Duration::from_millis(150);
        c.header_read_timeout = Duration::from_secs(60);
    });
    let (mut client, server) = tokio::io::duplex(4096);
    let task = tokio::spawn(serve::serve_connection(s, server, one_slot()));
    let started = Instant::now();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut buf)).await;
    assert!(started.elapsed() < Duration::from_secs(3));
    let _ = task.await;
}

#[tokio::test]
async fn connection_slot_is_held_until_the_connection_ends() {
    let slots = Arc::new(Semaphore::new(1));
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.connection_lifetime = Duration::from_millis(100)
    });
    let (_client, server) = tokio::io::duplex(1024);
    let permit = Arc::clone(&slots).try_acquire_owned().unwrap();
    assert!(
        Arc::clone(&slots).try_acquire_owned().is_err(),
        "cap of one holds"
    );
    let task = tokio::spawn(serve::serve_connection(s, server, permit));
    assert!(Arc::clone(&slots).try_acquire_owned().is_err());
    let _ = task.await;
    assert!(Arc::clone(&slots).try_acquire_owned().is_ok());
}

// ---- Listener lifecycle --------------------------------------------------

fn fake_model() -> Arc<dyn DashboardReadModel> {
    Arc::new(Fake::default())
}

#[tokio::test]
async fn bind_uses_literal_loopback_and_an_ephemeral_port() {
    let server = serve::bind(ServerConfig::loopback_v4(), fake_model(), ASSETS)
        .await
        .unwrap();
    let addr = server.local_addr();
    assert_eq!(addr.ip().to_string(), "127.0.0.1");
    assert_ne!(addr.port(), 0);
    let other = serve::bind(ServerConfig::loopback_v4(), fake_model(), ASSETS)
        .await
        .unwrap();
    assert_ne!(other.local_addr().port(), addr.port());
}

#[tokio::test]
async fn bind_can_use_ipv6_loopback_where_available() {
    match serve::bind(ServerConfig::loopback_v6(), fake_model(), ASSETS).await {
        Ok(s) => assert_eq!(s.local_addr().ip().to_string(), "::1"),
        Err(serve::ServeError::Bind(e)) => {
            assert_eq!(e.kind(), std::io::ErrorKind::AddrNotAvailable)
        }
        Err(e) => panic!("{e}"),
    }
}

#[tokio::test]
async fn bind_refuses_non_loopback_addresses() {
    for ip in ["0.0.0.0", "::", "192.0.2.1", "127.0.0.2"] {
        let ip: std::net::IpAddr = ip.parse().unwrap();
        assert!(ServerConfig::new(ip).is_err(), "{ip}");
    }
}

#[tokio::test]
async fn launch_url_carries_the_token_only_in_the_fragment() {
    let server = serve::bind(ServerConfig::loopback_v4(), fake_model(), ASSETS)
        .await
        .unwrap();
    let url = server.launch_url();
    let (base, frag) = url.split_once('#').unwrap();
    assert_eq!(
        base,
        format!("http://127.0.0.1:{}/", server.local_addr().port())
    );
    assert!(frag.starts_with("t=") && frag.len() == 2 + 64);
    assert!(!base.contains(&frag[2..]));
}

#[tokio::test]
async fn run_exits_on_shutdown_signal() {
    let server = serve::bind(ServerConfig::loopback_v4(), fake_model(), ASSETS)
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(server.run(async move {
        let _ = rx.await;
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!handle.is_finished());
    tx.send(()).unwrap();
    let why = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(why, ExitReason::Shutdown);
}

#[tokio::test]
async fn run_exits_after_the_idle_timeout() {
    let mut cfg = ServerConfig::loopback_v4();
    cfg.idle_timeout = Duration::from_millis(150);
    let server = serve::bind(cfg, fake_model(), ASSETS).await.unwrap();
    let started = Instant::now();
    let why = tokio::time::timeout(
        Duration::from_secs(5),
        server.run(std::future::pending::<()>()),
    )
    .await
    .unwrap();
    assert_eq!(why, ExitReason::Idle);
    assert!(started.elapsed() >= Duration::from_millis(140));
}

#[tokio::test]
async fn a_request_defers_the_idle_exit_but_a_rejected_host_does_not() {
    let s = shared_with(Arc::new(Fake::default()), |c| {
        c.idle_timeout = Duration::from_millis(300)
    });
    let t0 = s.idle_deadline();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // A foreign Host (scanner / DNS rebinding probe) is not activity.
    wire(&s, &req("GET", "/", &["Host: evil:1"])).await.unwrap();
    assert_eq!(s.idle_deadline(), t0);
    // A legitimate request is.
    wire(&s, &with_host("GET", "/", &[])).await.unwrap();
    assert!(s.idle_deadline() > t0);
    assert!(!s.idle_expired());
}
