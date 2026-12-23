//! Request handling: security gates, routing and responses (ADR-0028 D2).
//!
//! Gate order for every request, static or API: `Host` (421), `Origin` (403),
//! method (405), body (400); only then routing, and for `/api/*` the bearer
//! token (401). Errors never echo request headers or the token.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;

use bytes::Bytes;
use http_body_util::Full;
use hyper::header::{
    HeaderValue, ALLOW, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH,
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY, TRANSFER_ENCODING,
    WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
};
use hyper::http::request::Parts;
use hyper::{Method, Response, StatusCode};
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::assets::{self, Asset};
use crate::config::ServerConfig;
use crate::model::{DashboardReadModel, MetricsQuery, ReadError, TaskListQuery};
use crate::query;
use crate::token::RunToken;

pub(crate) const CSP: &str =
    "default-src 'self'; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const MAX_MESSAGE_CHARS: usize = 300;
const MAX_FILE_NAME: usize = 128;
const MAX_TASK_ID: usize = 128;
const MAX_CURSOR: usize = 256;
const MAX_TIMESTAMP: usize = 64;
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;

pub(crate) type Reply = Response<Full<Bytes>>;

pub(crate) struct Shared {
    model: Arc<dyn DashboardReadModel>,
    assets: &'static [Asset],
    token: RunToken,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    pub(crate) config: ServerConfig,
    last_activity: Mutex<Instant>,
    /// Bounds in-flight blocking reads. A permit moves into the blocking
    /// closure, so a read that outlives its request timeout keeps its slot
    /// until the thread really finishes (M1).
    reads: Arc<Semaphore>,
}

impl Shared {
    pub(crate) fn new(
        config: ServerConfig,
        model: Arc<dyn DashboardReadModel>,
        assets: &'static [Asset],
        token: RunToken,
        local: SocketAddr,
    ) -> Self {
        let port = local.port();
        let max_reads = config.max_blocking_reads;
        let mut allowed_hosts = vec![format!("localhost:{port}")];
        allowed_hosts.push(match local.ip() {
            IpAddr::V4(ip) => format!("{ip}:{port}"),
            IpAddr::V6(ip) => format!("[{ip}]:{port}"),
        });
        let allowed_origins = allowed_hosts
            .iter()
            .map(|h| format!("http://{h}"))
            .collect();
        Self {
            model,
            assets,
            token,
            allowed_hosts,
            allowed_origins,
            config,
            last_activity: Mutex::new(Instant::now()),
            reads: Arc::new(Semaphore::new(max_reads)),
        }
    }

    pub(crate) fn token(&self) -> &RunToken {
        &self.token
    }

    pub(crate) fn allowed_hosts(&self) -> &[String] {
        &self.allowed_hosts
    }

    /// Deadline after which the process exits for lack of requests.
    pub(crate) fn idle_deadline(&self) -> Instant {
        self.last_activity_instant() + self.config.idle_timeout
    }

    fn last_activity_instant(&self) -> Instant {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&self) {
        *self.last_activity.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    pub(crate) fn idle_expired(&self) -> bool {
        Instant::now() >= self.idle_deadline()
    }

    fn host_allowed(&self, parts: &Parts) -> bool {
        let mut hosts = parts.headers.get_all(HOST).iter();
        let (Some(host), None) = (hosts.next(), hosts.next()) else {
            return false;
        };
        let Ok(host) = host.to_str() else {
            return false;
        };
        if !self.allowed_hosts.contains(&host.to_ascii_lowercase()) {
            return false;
        }
        // An absolute-form request target must agree with the Host header.
        parts.uri.authority().is_none_or(|a| {
            self.allowed_hosts
                .contains(&a.as_str().to_ascii_lowercase())
        })
    }

    fn origin_allowed(&self, parts: &Parts) -> bool {
        let mut origins = parts.headers.get_all(ORIGIN).iter();
        match (origins.next(), origins.next()) {
            (None, _) => true,
            (Some(o), None) => o
                .to_str()
                .is_ok_and(|o| self.allowed_origins.contains(&o.to_ascii_lowercase())),
            _ => false,
        }
    }

    fn authorized(&self, parts: &Parts) -> bool {
        let mut values = parts.headers.get_all(AUTHORIZATION).iter();
        let (Some(v), None) = (values.next(), values.next()) else {
            return false;
        };
        let bytes = v.as_bytes();
        match bytes.split_at_checked(7) {
            Some((scheme, rest))
                if scheme[..6].eq_ignore_ascii_case(b"bearer") && scheme[6] == b' ' =>
            {
                self.token.matches(rest)
            }
            _ => false,
        }
    }

    pub(crate) async fn handle(&self, parts: &Parts) -> Reply {
        let mut reply = self.dispatch(parts).await;
        // The body is never read, so bytes after a rejected body must not be
        // parsed as the next pipelined request (L2).
        if has_body(parts) {
            reply
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        finish(reply)
    }

    async fn dispatch(&self, parts: &Parts) -> Reply {
        if !self.host_allowed(parts) {
            return problem(
                StatusCode::MISDIRECTED_REQUEST,
                "host_not_allowed",
                "host not allowed",
            );
        }
        if !self.origin_allowed(parts) {
            return problem(
                StatusCode::FORBIDDEN,
                "forbidden_origin",
                "origin not allowed",
            );
        }
        let is_head = parts.method == Method::HEAD;
        if parts.method != Method::GET && !is_head {
            let mut r = problem(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "only GET and HEAD are supported",
            );
            r.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
            return r;
        }
        if has_body(parts) {
            return problem(
                StatusCode::BAD_REQUEST,
                "bad_request",
                "request body not allowed",
            );
        }

        let path = parts.uri.path();
        if path == "/api" || path.starts_with("/api/") {
            if !self.authorized(parts) {
                let mut r = problem(StatusCode::UNAUTHORIZED, "unauthorized", "unauthorized");
                r.headers_mut()
                    .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
                return r;
            }
            // Only authenticated API calls and the index page count as
            // activity; asset probes and 401s do not keep the process alive.
            self.touch();
            return self.api(path, parts.uri.query()).await;
        }
        if matches!(path, "/" | "/index.html") {
            self.touch();
        }
        self.static_asset(path)
    }

    fn static_asset(&self, path: &str) -> Reply {
        let key = match path {
            "/" | "/index.html" => Some(assets::INDEX_PATH.to_string()),
            _ => path
                .strip_prefix("/assets/")
                .filter(|f| valid_file_name(f))
                .map(|f| format!("assets/{f}")),
        };
        match key.and_then(|k| assets::find(self.assets, &k)) {
            Some(a) => reply(StatusCode::OK, a.content_type, Bytes::from_static(a.bytes)),
            None => not_found(),
        }
    }

    async fn api(&self, path: &str, query: Option<&str>) -> Reply {
        let Some(rest) = path.strip_prefix("/api/v1/") else {
            return not_found();
        };
        let Some(pairs) = query::parse(query) else {
            return bad_request("malformed query string");
        };
        match rest {
            "meta" => {
                let idle = self.config.idle_timeout.as_secs();
                match self.read(|m| m.meta()).await {
                    Ok(Value::Object(mut o)) => {
                        o.insert("contract".into(), json!("libra.local-dashboard.v1"));
                        o.insert("read_only".into(), json!(true));
                        o.insert("idle_exit_secs".into(), json!(idle));
                        json_reply(&Value::Object(o))
                    }
                    Ok(_) => internal(),
                    Err(r) => *r,
                }
            }
            "budget" => self.json(|m| m.budget()).await,
            "sync" => self.json(|m| m.sync_status()).await,
            "metrics" => match metrics_query(&pairs) {
                Ok(q) => self.json(move |m| m.metrics(&q)).await,
                Err(msg) => bad_request(msg),
            },
            "tasks" => match task_list_query(&pairs) {
                Ok(q) => self.json(move |m| m.list_tasks(&q)).await,
                Err(msg) => bad_request(msg),
            },
            _ => match rest.strip_prefix("tasks/") {
                Some(raw) => {
                    let id = query::percent_decode(raw).filter(|id| valid_task_id(id));
                    match id {
                        Some(id) => match self.read(move |m| m.task(&id)).await {
                            Ok(Some(v)) => json_reply(&v),
                            Ok(None) => not_found(),
                            Err(r) => *r,
                        },
                        None => not_found(),
                    }
                }
                None => not_found(),
            },
        }
    }

    async fn json<F>(&self, f: F) -> Reply
    where
        F: FnOnce(&dyn DashboardReadModel) -> Result<Value, ReadError> + Send + 'static,
    {
        match self.read(f).await {
            Ok(v) => json_reply(&v),
            Err(r) => *r,
        }
    }

    /// Run one read on a blocking thread under the request timeout.
    async fn read<T, F>(&self, f: F) -> Result<T, Box<Reply>>
    where
        T: Send + 'static,
        F: FnOnce(&dyn DashboardReadModel) -> Result<T, ReadError> + Send + 'static,
    {
        let Ok(permit) = Arc::clone(&self.reads).try_acquire_owned() else {
            return Err(Box::new(problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "too many reads in flight; retry shortly",
            )));
        };
        let model = Arc::clone(&self.model);
        let job = tokio::task::spawn_blocking(move || {
            let out = f(model.as_ref());
            drop(permit);
            out
        });
        match tokio::time::timeout(self.config.request_timeout, job).await {
            Err(_) => Err(Box::new(problem(
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
                "the read timed out",
            ))),
            Ok(Err(_)) => Err(Box::new(internal())),
            Ok(Ok(Err(ReadError::BadRequest(m)))) => Err(Box::new(bad_request(&m))),
            Ok(Ok(Err(ReadError::Internal(_)))) => Err(Box::new(internal())),
            Ok(Ok(Ok(v))) => Ok(v),
        }
    }
}

fn has_body(parts: &Parts) -> bool {
    if parts.headers.contains_key(TRANSFER_ENCODING) {
        return true;
    }
    parts
        .headers
        .get_all(CONTENT_LENGTH)
        .iter()
        .any(|v| v.as_bytes() != b"0")
}

fn valid_file_name(f: &str) -> bool {
    !f.is_empty()
        && f.len() <= MAX_FILE_NAME
        && f.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn valid_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_TASK_ID
        && !id.contains('/')
        && !id.chars().any(char::is_control)
}

fn get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn bounded(
    v: Option<&str>,
    max: usize,
    what: &'static str,
) -> Result<Option<String>, &'static str> {
    match v {
        None => Ok(None),
        Some(s) if s.len() <= max => Ok(Some(s.to_string())),
        Some(_) => Err(what),
    }
}

fn task_list_query(pairs: &[(String, String)]) -> Result<TaskListQuery, &'static str> {
    let limit = match get(pairs, "limit") {
        None => DEFAULT_LIMIT,
        Some(s) => s
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or("limit must be an integer from 1 to 200")?,
    };
    Ok(TaskListQuery {
        limit,
        cursor: bounded(get(pairs, "cursor"), MAX_CURSOR, "cursor too long")?,
        since: bounded(get(pairs, "since"), MAX_TIMESTAMP, "since too long")?,
        outcome_class: bounded(get(pairs, "outcome_class"), 64, "outcome_class too long")?,
    })
}

fn metrics_query(pairs: &[(String, String)]) -> Result<MetricsQuery, &'static str> {
    Ok(MetricsQuery {
        since: bounded(get(pairs, "since"), MAX_TIMESTAMP, "since too long")?,
        until: bounded(get(pairs, "until"), MAX_TIMESTAMP, "until too long")?,
    })
}

fn reply(status: StatusCode, content_type: &str, body: Bytes) -> Reply {
    let mut r = Response::new(Full::new(body));
    *r.status_mut() = status;
    if let Ok(v) = HeaderValue::from_str(content_type) {
        r.headers_mut().insert(CONTENT_TYPE, v);
    }
    r
}

fn json_reply(v: &Value) -> Reply {
    match serde_json::to_vec(v) {
        Ok(b) => reply(StatusCode::OK, "application/json", Bytes::from(b)),
        Err(_) => internal(),
    }
}

fn problem(status: StatusCode, kind: &str, message: &str) -> Reply {
    let message: String = message.chars().take(MAX_MESSAGE_CHARS).collect();
    let body = json!({ "error": kind, "message": message }).to_string();
    reply(status, "application/json", Bytes::from(body))
}

fn bad_request(message: &str) -> Reply {
    problem(StatusCode::BAD_REQUEST, "bad_request", message)
}

fn not_found() -> Reply {
    problem(StatusCode::NOT_FOUND, "not_found", "not found")
}

fn internal() -> Reply {
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "internal error",
    )
}

/// Headers on every response. No CORS header is ever added.
fn finish(mut r: Reply) -> Reply {
    let h = r.headers_mut();
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
