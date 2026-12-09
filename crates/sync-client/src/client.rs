//! The HTTP client: endpoint, credential, the checked resolver and
//! [`SyncClient::post_batch`].

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use hyper::{Method, Request, Uri};
use hyper_util::client::legacy::connect::dns::Name;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use tower_service::Service;

use crate::outcome::{classify_response, BatchOutcome, PauseReason, RetryReason, SentBatch};
use crate::policy::{DenyReason, DestinationPolicy};

/// Control-plane ingest route, appended to the configured base URL.
pub const INGEST_PATH: &str = "/v1/ingest/batches";
/// Largest request body (the control plane's default cap is 1 MiB).
pub const MAX_REQUEST_BYTES: usize = 512 * 1024;
/// Largest response body read (a batch response is a few KiB).
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// TCP connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total time for one request, response body included.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a client could not be built or a request could not be made. Never
/// carries the endpoint text or the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("the endpoint is not an acceptable sync URL")]
    Endpoint,
    #[error("the credential is not usable")]
    Credential,
    #[error("the request body is over the size cap")]
    RequestTooLarge,
    #[error("the delivery runtime could not start")]
    Runtime,
    #[error("the extra trust anchors are not usable")]
    TrustAnchors,
}

/// The bearer credential: redacted everywhere, never displayed.
#[derive(Clone)]
pub struct Credential(String);

impl Credential {
    /// Visible ASCII, no whitespace, 1..=512 bytes.
    pub fn new(value: impl Into<String>) -> Result<Self, ClientError> {
        let value = value.into();
        let ok =
            (1..=512).contains(&value.len()) && value.bytes().all(|b| (b'!'..=b'~').contains(&b));
        if ok {
            Ok(Self(value))
        } else {
            Err(ClientError::Credential)
        }
    }

    fn header(&self) -> Result<HeaderValue, ClientError> {
        let mut v = HeaderValue::from_str(&format!("Bearer {}", self.0))
            .map_err(|_| ClientError::Credential)?;
        v.set_sensitive(true);
        Ok(v)
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credential(<redacted>)")
    }
}

/// A validated base URL: `https://host[:port][/path]`, or `http://` to a
/// loopback literal behind the dev flag. No userinfo, query or fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    https: bool,
    host: String,
    port: u16,
    base_path: String,
}

fn is_loopback_name(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Endpoint {
    /// Parse and validate. `allow_loopback_dev` permits plaintext `http` to a
    /// loopback host (tests and local development only).
    pub fn parse(raw: &str, allow_loopback_dev: bool) -> Result<Self, ClientError> {
        let bad = ClientError::Endpoint;
        if raw.is_empty()
            || raw.len() > 512
            || raw
                .bytes()
                .any(|b| !b.is_ascii_graphic() || matches!(b, b'\\' | b'?' | b'#'))
        {
            return Err(bad);
        }
        let (https, rest) = match raw.strip_prefix("https://") {
            Some(r) => (true, r),
            None => (false, raw.strip_prefix("http://").ok_or(bad)?),
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(bad);
        }
        let (host, port_text) = if let Some(inner) = authority.strip_prefix('[') {
            let (h, tail) = inner.split_once(']').ok_or(bad)?;
            if h.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(bad);
            }
            let port = match tail {
                "" => None,
                t => Some(t.strip_prefix(':').ok_or(bad)?),
            };
            (h.to_string(), port)
        } else {
            let (h, p) = match authority.split_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (authority, None),
            };
            let name_ok = !h.is_empty()
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !name_ok {
                return Err(bad);
            }
            (h.to_ascii_lowercase(), p)
        };
        let default_port = if https { 443 } else { 80 };
        let port = match port_text {
            None => default_port,
            Some(p) => p.parse::<u16>().ok().filter(|p| *p != 0).ok_or(bad)?,
        };
        if !https && !(allow_loopback_dev && is_loopback_name(&host)) {
            return Err(bad);
        }
        let path_ok = path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~'));
        if !path_ok || path.contains("//") || path.split('/').any(|s| s == "." || s == "..") {
            return Err(bad);
        }
        Ok(Self {
            https,
            host,
            port,
            base_path: path.trim_end_matches('/').to_string(),
        })
    }

    /// Whether the scheme is `https`.
    pub fn is_https(&self) -> bool {
        self.https
    }

    /// The host as an IP when the endpoint names one (the resolver, and so the
    /// deny-list hook inside it, is never consulted for a literal).
    fn ip_literal(&self) -> Option<IpAddr> {
        self.host.parse().ok()
    }

    fn uri(&self) -> Result<Uri, ClientError> {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let scheme = if self.https { "https" } else { "http" };
        format!(
            "{scheme}://{host}:{}{}{INGEST_PATH}",
            self.port, self.base_path
        )
        .parse()
        .map_err(|_| ClientError::Endpoint)
    }
}

/// Everything the client needs. `Debug` never shows the credential.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub endpoint: Endpoint,
    pub credential: Credential,
    /// `--allow-private-network`: lifts private and CGNAT only.
    pub allow_private_network: bool,
    /// Dev/test only: plaintext to loopback, and loopback destinations.
    pub allow_loopback_dev: bool,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub max_request_bytes: usize,
    pub max_response_bytes: usize,
    /// Operator-supplied trust anchors (DER certificates) added to the webpki
    /// roots for this one endpoint (ADR-0028 D11). Empty by default.
    pub extra_roots: Vec<Vec<u8>>,
}

impl ClientConfig {
    /// Defaults per the design note: strict policy, 10 s / 30 s timeouts,
    /// 512 KiB request and 256 KiB response caps.
    pub fn new(endpoint: Endpoint, credential: Credential) -> Self {
        Self {
            endpoint,
            credential,
            allow_private_network: false,
            allow_loopback_dev: false,
            connect_timeout: CONNECT_TIMEOUT,
            request_timeout: REQUEST_TIMEOUT,
            max_request_bytes: MAX_REQUEST_BYTES,
            max_response_bytes: MAX_RESPONSE_BYTES,
            extra_roots: Vec::new(),
        }
    }

    fn policy(&self) -> DestinationPolicy {
        DestinationPolicy {
            allow_private: self.allow_private_network,
            allow_loopback: self.allow_loopback_dev,
        }
    }
}

type RefusalSlot = Arc<Mutex<Option<DenyReason>>>;

/// Where names are resolved. The production implementation asks the system
/// resolver; tests substitute a stub to prove that every connect resolves
/// afresh and that a changed answer is checked again.
#[doc(hidden)]
pub trait Lookup: Send + Sync + 'static {
    fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a>;
}

/// The boxed future a [`Lookup`] returns.
#[doc(hidden)]
pub type LookupFuture<'a> =
    Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>>;

struct SystemLookup;

impl Lookup for SystemLookup {
    fn lookup<'a>(&'a self, host: &'a str) -> LookupFuture<'a> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, 0)).await?.collect()) })
    }
}

/// Resolves a name and refuses the whole answer if any address is denied; the
/// connector then connects to exactly the addresses returned here, so a second
/// DNS answer can never swap in a denied one. Runs at every connect.
#[derive(Clone)]
struct CheckedResolver {
    policy: DestinationPolicy,
    refusal: RefusalSlot,
    lookup: Arc<dyn Lookup>,
}

impl Service<Name> for CheckedResolver {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = std::io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let policy = self.policy;
        let refusal = Arc::clone(&self.refusal);
        let lookup = Arc::clone(&self.lookup);
        Box::pin(async move {
            let addrs = lookup.lookup(name.as_str()).await?;
            if let Err(reason) = policy.check_all(&addrs) {
                if let Ok(mut slot) = refusal.lock() {
                    *slot = Some(reason);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    reason,
                ));
            }
            Ok(addrs.into_iter())
        })
    }
}

type HttpClient = Client<hyper_rustls::HttpsConnector<HttpConnector<CheckedResolver>>, Full<Bytes>>;

/// The sync HTTP client. One request at a time is the intended use.
pub struct SyncClient {
    cfg: ClientConfig,
    client: HttpClient,
    refusal: RefusalSlot,
}

impl std::fmt::Debug for SyncClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncClient")
            .field("cfg", &self.cfg)
            .finish_non_exhaustive()
    }
}

/// Walk an error chain for our refusal marker.
fn refused_in_chain(e: &(dyn std::error::Error + 'static)) -> Option<DenyReason> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if let Some(r) = err.downcast_ref::<DenyReason>() {
            return Some(*r);
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            if let Some(r) = io.get_ref().and_then(|i| i.downcast_ref::<DenyReason>()) {
                return Some(*r);
            }
        }
        cur = err.source();
    }
    None
}

enum Fetched {
    Response {
        status: u16,
        retry_after: Option<String>,
        body: Bytes,
    },
    ResponseTooLarge,
    BodyError,
}

impl SyncClient {
    /// Build a client. Plaintext is accepted only for a loopback endpoint with
    /// `allow_loopback_dev` set.
    pub fn new(cfg: ClientConfig) -> Result<Self, ClientError> {
        Self::new_with_lookup(cfg, Arc::new(SystemLookup))
    }

    /// [`Self::new`] with a substitute name lookup (test seam). Every other
    /// rule, including the deny-list on the looked-up answer, is unchanged.
    #[doc(hidden)]
    pub fn new_with_lookup(
        mut cfg: ClientConfig,
        lookup: Arc<dyn Lookup>,
    ) -> Result<Self, ClientError> {
        if !cfg.endpoint.is_https() && !cfg.allow_loopback_dev {
            return Err(ClientError::Endpoint);
        }
        // A caller can lower the limits, never raise them past the ceilings.
        cfg.max_request_bytes = cfg.max_request_bytes.min(MAX_REQUEST_BYTES);
        cfg.max_response_bytes = cfg.max_response_bytes.min(MAX_RESPONSE_BYTES);
        cfg.connect_timeout = cfg.connect_timeout.min(CONNECT_TIMEOUT);
        cfg.request_timeout = cfg.request_timeout.min(REQUEST_TIMEOUT);
        cfg.endpoint.uri()?;
        cfg.credential.header()?;
        let refusal: RefusalSlot = Arc::new(Mutex::new(None));
        let mut http = HttpConnector::new_with_resolver(CheckedResolver {
            policy: cfg.policy(),
            refusal: Arc::clone(&refusal),
            lookup,
        });
        http.enforce_http(false);
        http.set_connect_timeout(Some(cfg.connect_timeout));
        let tls =
            crate::trust::tls_config(&cfg.extra_roots).map_err(|_| ClientError::TrustAnchors)?;
        let builder = hyper_rustls::HttpsConnectorBuilder::new().with_tls_config(tls);
        let https = if cfg.endpoint.is_https() {
            builder.https_only().enable_http1().wrap_connector(http)
        } else {
            builder.https_or_http().enable_http1().wrap_connector(http)
        };
        // No redirect following (the legacy client has none), no proxy (no
        // environment variable is read) and no idle pool, so every request
        // resolves and checks its destination afresh.
        let client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .build(https);
        Ok(Self {
            cfg,
            client,
            refusal,
        })
    }

    /// POST one canonical-JSON batch and classify the answer. Transport
    /// failures are outcomes (`Retry` or `Pause`), not errors; an error means
    /// nothing was sent.
    pub async fn post_batch(
        &self,
        body: Vec<u8>,
        sent: &SentBatch,
    ) -> Result<BatchOutcome, ClientError> {
        if body.len() > self.cfg.max_request_bytes {
            return Err(ClientError::RequestTooLarge);
        }
        // A literal-IP endpoint never reaches the resolver: check it here.
        if let Some(ip) = self.cfg.endpoint.ip_literal() {
            if self.cfg.policy().check_ip(ip).is_err() {
                return Ok(BatchOutcome::Pause(PauseReason::DestinationRefused));
            }
        }
        let request = Request::builder()
            .method(Method::POST)
            .uri(self.cfg.endpoint.uri()?)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json")
            .header(USER_AGENT, "libra-governor-sync/0.1")
            .header(AUTHORIZATION, self.cfg.credential.header()?)
            .body(Full::new(Bytes::from(body)))
            .map_err(|_| ClientError::Endpoint)?;

        if let Ok(mut slot) = self.refusal.lock() {
            *slot = None;
        }
        let max_response = self.cfg.max_response_bytes;
        let attempt = async {
            let response = self.client.request(request).await?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let limited = Limited::new(response.into_body(), max_response);
            Ok::<Fetched, hyper_util::client::legacy::Error>(match limited.collect().await {
                Ok(collected) => Fetched::Response {
                    status,
                    retry_after,
                    body: collected.to_bytes(),
                },
                Err(e) if e.downcast_ref::<LengthLimitError>().is_some() => {
                    Fetched::ResponseTooLarge
                }
                Err(_) => Fetched::BodyError,
            })
        };

        Ok(
            match tokio::time::timeout(self.cfg.request_timeout, attempt).await {
                Err(_elapsed) => retry(RetryReason::Timeout),
                Ok(Err(e)) => {
                    let refused = refused_in_chain(&e)
                        .or_else(|| self.refusal.lock().ok().and_then(|slot| *slot));
                    match refused {
                        Some(_) => BatchOutcome::Pause(PauseReason::DestinationRefused),
                        None => retry(RetryReason::NetworkUnreachable),
                    }
                }
                Ok(Ok(Fetched::Response {
                    status,
                    retry_after,
                    body,
                })) => classify_response(status, retry_after.as_deref(), &body, sent),
                Ok(Ok(Fetched::ResponseTooLarge)) => BatchOutcome::Pause(
                    PauseReason::UnexpectedResponse("response_too_large".into()),
                ),
                Ok(Ok(Fetched::BodyError)) => retry(RetryReason::NetworkUnreachable),
            },
        )
    }
}

/// A [`SyncClient`] that owns a small single-thread runtime, for callers that
/// are plain threads (the daemon's `sync_tick`) and have no async runtime of
/// their own. Must not be used from inside another tokio runtime.
pub struct BlockingSyncClient {
    client: SyncClient,
    runtime: tokio::runtime::Runtime,
}

impl std::fmt::Debug for BlockingSyncClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockingSyncClient")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl BlockingSyncClient {
    pub fn new(cfg: ClientConfig) -> Result<Self, ClientError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ClientError::Runtime)?;
        // The client builds its connector inside the runtime context.
        let client = {
            let _guard = runtime.enter();
            SyncClient::new(cfg)?
        };
        Ok(Self { client, runtime })
    }

    /// [`SyncClient::post_batch`], blocking the calling thread.
    pub fn post_batch(&self, body: Vec<u8>, sent: &SentBatch) -> Result<BatchOutcome, ClientError> {
        self.runtime.block_on(self.client.post_batch(body, sent))
    }
}

fn retry(reason: RetryReason) -> BatchOutcome {
    BatchOutcome::Retry {
        reason,
        retry_after: None,
        detail: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_is_redacted_and_validated() {
        let c = Credential::new("s3cr3t-token").unwrap();
        assert!(!format!("{c:?}").contains("s3cr3t"));
        for bad in ["", "has space", "new\nline", "caf\u{e9}"] {
            assert_eq!(Credential::new(bad).unwrap_err(), ClientError::Credential);
        }
        assert!(Credential::new("x".repeat(513)).is_err());
        assert!(Credential::new("x".repeat(512)).is_ok());
    }

    #[test]
    fn the_config_debug_never_shows_the_credential() {
        let cfg = ClientConfig::new(
            Endpoint::parse("https://sync.example.test", false).unwrap(),
            Credential::new("super-secret-credential").unwrap(),
        );
        let text = format!("{cfg:?}");
        assert!(!text.contains("super-secret"));
        assert!(text.contains("redacted"));
    }

    #[test]
    fn endpoints_accept_plain_https_and_nothing_else() {
        let ok = Endpoint::parse("https://Sync.Example.test:8443/cp/", false).unwrap();
        assert_eq!(
            ok.uri().unwrap().to_string(),
            "https://sync.example.test:8443/cp/v1/ingest/batches"
        );
        assert_eq!(
            Endpoint::parse("https://sync.example.test", false)
                .unwrap()
                .uri()
                .unwrap()
                .to_string(),
            "https://sync.example.test:443/v1/ingest/batches"
        );
        assert!(Endpoint::parse("https://[2001:db8::1]:8443", false).is_ok());
        for bad in [
            "",
            "ftp://x.test",
            "x.test",
            "http://sync.example.test",
            "http://127.0.0.1:1",
            "https://u:p@x.test",
            "https://x.test/?q=1",
            "https://x.test/#f",
            "https://:443",
            "https://x.test:0",
            "https://x.test:99999",
            "https://x .test",
            "https://x.test/a//b",
            "https://x.test/../a",
            "https://x.test\\evil",
            "https://[::1",
            "https://[nothex]",
            "https://x_y.test",
        ] {
            assert_eq!(
                Endpoint::parse(bad, false).unwrap_err(),
                ClientError::Endpoint,
                "{bad}"
            );
        }
    }

    #[test]
    fn plaintext_is_loopback_and_dev_flag_only() {
        assert!(Endpoint::parse("http://127.0.0.1:8080", true).is_ok());
        assert!(Endpoint::parse("http://localhost:8080", true).is_ok());
        assert!(Endpoint::parse("http://[::1]:8080", true).is_ok());
        assert!(Endpoint::parse("http://127.0.0.1:8080", false).is_err());
        assert!(Endpoint::parse("http://sync.example.test", true).is_err());
        assert!(Endpoint::parse("http://10.0.0.1", true).is_err());
        let cfg = ClientConfig::new(
            Endpoint::parse("http://127.0.0.1:8080", true).unwrap(),
            Credential::new("t").unwrap(),
        );
        // The dev flag must be set on the config too.
        assert_eq!(SyncClient::new(cfg).unwrap_err(), ClientError::Endpoint);
    }

    #[test]
    fn the_refusal_marker_is_found_through_a_wrapped_io_error() {
        let io = std::io::Error::new(std::io::ErrorKind::PermissionDenied, DenyReason::LinkLocal);
        assert_eq!(refused_in_chain(&io), Some(DenyReason::LinkLocal));
        let other = std::io::Error::other("boom");
        assert_eq!(refused_in_chain(&other), None);
    }

    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A lookup that returns scripted answers, one per call (the last repeats),
    /// and counts its calls.
    struct Scripted {
        answers: Mutex<Vec<Vec<SocketAddr>>>,
        calls: AtomicUsize,
    }

    impl Scripted {
        fn new(answers: Vec<Vec<SocketAddr>>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers),
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl Lookup for Scripted {
        fn lookup<'a>(&'a self, _host: &'a str) -> LookupFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut answers = self.answers.lock().unwrap();
            let next = if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0].clone()
            };
            Box::pin(async move { Ok(next) })
        }
    }

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn resolver(lookup: Arc<dyn Lookup>, policy: DestinationPolicy) -> CheckedResolver {
        CheckedResolver {
            policy,
            refusal: Arc::default(),
            lookup,
        }
    }

    #[tokio::test]
    async fn a_mixed_good_and_bad_answer_is_refused_whole() {
        let lookup = Scripted::new(vec![vec![addr("8.8.8.8:0"), addr("169.254.169.254:0")]]);
        let mut r = resolver(lookup, DestinationPolicy::default());
        let err = r
            .call(Name::from_str("sync.example.test").unwrap())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            err.get_ref().and_then(|i| i.downcast_ref::<DenyReason>()),
            Some(&DenyReason::Metadata)
        );
        assert_eq!(*r.refusal.lock().unwrap(), Some(DenyReason::Metadata));
    }

    #[tokio::test]
    async fn only_checked_addresses_are_handed_to_the_connector() {
        let lookup = Scripted::new(vec![vec![addr("8.8.8.8:0"), addr("1.1.1.1:0")]]);
        let mut r = resolver(lookup, DestinationPolicy::default());
        let got: Vec<SocketAddr> = r
            .call(Name::from_str("sync.example.test").unwrap())
            .await
            .unwrap()
            .collect();
        assert_eq!(got, [addr("8.8.8.8:0"), addr("1.1.1.1:0")]);
    }

    #[tokio::test]
    async fn the_resolver_looks_up_afresh_on_every_call_and_rechecks_a_changed_answer() {
        let lookup = Scripted::new(vec![
            vec![addr("8.8.8.8:0")],
            vec![addr("169.254.169.254:0")],
        ]);
        let mut r = resolver(lookup.clone(), DestinationPolicy::default());
        let name = || Name::from_str("sync.example.test").unwrap();
        assert!(r.call(name()).await.is_ok());
        assert!(
            r.call(name()).await.is_err(),
            "the changed answer is denied"
        );
        assert_eq!(lookup.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn config_limits_are_clamped_to_the_ceilings() {
        let mut cfg = ClientConfig::new(
            Endpoint::parse("https://sync.example.test", false).unwrap(),
            Credential::new("t").unwrap(),
        );
        cfg.max_request_bytes = usize::MAX;
        cfg.max_response_bytes = usize::MAX;
        cfg.connect_timeout = Duration::from_secs(3600);
        cfg.request_timeout = Duration::from_secs(3600);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = rt.enter();
        let c = SyncClient::new(cfg).unwrap();
        assert_eq!(c.cfg.max_request_bytes, MAX_REQUEST_BYTES);
        assert_eq!(c.cfg.max_response_bytes, MAX_RESPONSE_BYTES);
        assert_eq!(c.cfg.connect_timeout, CONNECT_TIMEOUT);
        assert_eq!(c.cfg.request_timeout, REQUEST_TIMEOUT);
    }
}
