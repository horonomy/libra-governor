//! The client against an in-process fake ingest server on loopback. No
//! external network: the only socket is a `127.0.0.1` listener.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libra_governor_sync_client::{
    build_batch, BatchOutcome, BlockingSyncClient, ClientConfig, ClientError, Credential, Endpoint,
    EnvelopeInput, PauseReason, RecordStatus, RetryReason, SentBatch, SyncClient,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

type Check = Box<dyn Fn(&BatchOutcome) -> bool>;
type Case = (u16, &'static str, Check);

const TOKEN: &str = "tok-9f8e7d6c5b4a-never-log-me";

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone)]
struct Canned {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    delay: Duration,
}

fn canned(status: u16, body: &str) -> Canned {
    Canned {
        status,
        headers: vec![],
        body: body.as_bytes().to_vec(),
        delay: Duration::ZERO,
    }
}

struct Fake {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// Serves the queued responses in order (the last one repeats).
async fn fake(mut responses: VecDeque<Canned>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i + 4);
                }
            };
            let Some(end) = header_end else { continue };
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let mut lines = head.split("\r\n");
            let mut first = lines.next().unwrap_or("").split(' ');
            let method = first.next().unwrap_or("").to_string();
            let path = first.next().unwrap_or("").to_string();
            let headers: Vec<(String, String)> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                .collect();
            let want: usize = headers
                .iter()
                .find(|(k, _)| k == "content-length")
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            while buf.len() < end + want {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = buf[end..].to_vec();
            log.lock().unwrap().push(Seen {
                method,
                path,
                headers,
                body,
            });
            let reply = if responses.len() > 1 {
                responses.pop_front().unwrap()
            } else {
                responses
                    .front()
                    .cloned()
                    .unwrap_or_else(|| canned(500, ""))
            };
            tokio::time::sleep(reply.delay).await;
            let mut out = format!(
                "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                reply.status,
                reply.body.len()
            );
            for (k, v) in &reply.headers {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            let _ = sock.write_all(out.as_bytes()).await;
            let _ = sock.write_all(&reply.body).await;
            let _ = sock.shutdown().await;
        }
    });
    Fake { port, seen }
}

fn client(port: u16) -> SyncClient {
    let mut cfg = ClientConfig::new(
        Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_loopback_dev = true;
    cfg.request_timeout = Duration::from_millis(400);
    cfg.connect_timeout = Duration::from_millis(400);
    SyncClient::new(cfg).unwrap()
}

fn batch(n: usize) -> (Vec<u8>, SentBatch, String) {
    let records: Vec<String> = (0..n).map(|i| format!(r#"{{"i":{i}}}"#)).collect();
    let batch_id = Uuid::new_v4();
    let built = build_batch(&EnvelopeInput {
        installation_id: Uuid::nil(),
        batch_id,
        sent_at: "2026-12-04T00:00:00Z",
        field_set_digest: &"d".repeat(64),
        records: &records,
        gap_count: 0,
        gap_since: None,
    })
    .unwrap();
    (
        built.body,
        SentBatch {
            batch_id: batch_id.to_string(),
            record_count: n,
        },
        built.records_digest,
    )
}

fn ok_body(sent: &SentBatch, statuses: &[&str]) -> String {
    let results: Vec<String> = statuses
        .iter()
        .enumerate()
        .map(|(i, s)| format!(r#"{{"index":{i},"record_id":null,"status":"{s}","reason":null}}"#))
        .collect();
    format!(
        r#"{{"batch_id":"{}","results":[{}]}}"#,
        sent.batch_id,
        results.join(",")
    )
}

#[tokio::test]
async fn a_200_returns_per_record_statuses_and_sends_the_contract_request() {
    let (body, sent, _) = batch(4);
    let f = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted", "duplicate", "rejected", "conflict"]),
    )]))
    .await;
    let out = client(f.port)
        .post_batch(body.clone(), &sent)
        .await
        .unwrap();
    let BatchOutcome::Results(r) = out else {
        panic!("{out:?}")
    };
    let got: Vec<_> = r.iter().map(|x| x.status).collect();
    assert_eq!(
        got,
        [
            RecordStatus::Accepted,
            RecordStatus::Duplicate,
            RecordStatus::Rejected,
            RecordStatus::Conflict
        ]
    );
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("POST", "/v1/ingest/batches")
    );
    let h = |k: &str| {
        seen[0]
            .headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        h("authorization").as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(h("content-type").as_deref(), Some("application/json"));
    assert_eq!(seen[0].body, body);
}

#[tokio::test]
async fn a_replay_sends_byte_identical_records_under_the_same_batch_id() {
    let (body, sent, _) = batch(3);
    let f = fake(VecDeque::from([
        canned(503, r#"{"detail":"ingest_busy"}"#),
        canned(200, &ok_body(&sent, &["accepted", "accepted", "accepted"])),
    ]))
    .await;
    let c = client(f.port);
    let first = c.post_batch(body.clone(), &sent).await.unwrap();
    assert!(matches!(
        first,
        BatchOutcome::Retry {
            reason: RetryReason::ServerError,
            ..
        }
    ));
    let second = c.post_batch(body.clone(), &sent).await.unwrap();
    assert!(matches!(second, BatchOutcome::Results(_)));
    let seen = f.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, seen[1].body);
}

#[tokio::test]
async fn batch_level_codes_map_per_the_d9_table() {
    let (body, sent, _) = batch(1);
    let cases: Vec<Case> = vec![
        (
            409,
            r#"{"detail":"batch_conflict"}"#,
            Box::new(|o| matches!(o, BatchOutcome::BatchConflict)),
        ),
        (
            401,
            r#"{"detail":"not_authenticated"}"#,
            Box::new(|o| matches!(o, BatchOutcome::Pause(PauseReason::CredentialRejected))),
        ),
        (
            403,
            r#"{"detail":"installation_mismatch"}"#,
            Box::new(|o| matches!(o, BatchOutcome::Pause(PauseReason::InstallationMismatch))),
        ),
        (
            422,
            r#"{"detail":"schema_version_unsupported"}"#,
            Box::new(|o| {
                matches!(
                    o,
                    BatchOutcome::Pause(PauseReason::SchemaVersionUnsupported)
                )
            }),
        ),
        (
            422,
            r#"{"detail":"field_set_digest_rejected"}"#,
            Box::new(|o| matches!(o, BatchOutcome::Pause(PauseReason::FieldSetDigestRejected))),
        ),
        (
            422,
            r#"{"detail":"records_count_invalid"}"#,
            Box::new(
                |o| matches!(o, BatchOutcome::Pause(PauseReason::UnexpectedResponse(c)) if c == "records_count_invalid"),
            ),
        ),
        (
            404,
            "",
            Box::new(|o| matches!(o, BatchOutcome::Pause(PauseReason::UnexpectedResponse(_)))),
        ),
        (
            500,
            r#"{"detail":"ingest_failed"}"#,
            Box::new(|o| {
                matches!(
                    o,
                    BatchOutcome::Retry {
                        reason: RetryReason::ServerError,
                        ..
                    }
                )
            }),
        ),
        (
            503,
            r#"{"detail":"ingest_busy"}"#,
            Box::new(|o| {
                matches!(
                    o,
                    BatchOutcome::Retry {
                        reason: RetryReason::ServerError,
                        ..
                    }
                )
            }),
        ),
        (
            429,
            "",
            Box::new(|o| {
                matches!(
                    o,
                    BatchOutcome::Retry {
                        reason: RetryReason::RateLimited,
                        ..
                    }
                )
            }),
        ),
    ];
    for (status, text, check) in cases {
        let f = fake(VecDeque::from([canned(status, text)])).await;
        let out = client(f.port)
            .post_batch(body.clone(), &sent)
            .await
            .unwrap();
        assert!(check(&out), "{status}: {out:?}");
    }
}

#[tokio::test]
async fn retry_after_is_parsed_from_the_header() {
    let (body, sent, _) = batch(1);
    let mut r = canned(429, "");
    r.headers.push(("retry-after".into(), "42".into()));
    let f = fake(VecDeque::from([r])).await;
    let out = client(f.port).post_batch(body, &sent).await.unwrap();
    assert!(
        matches!(out, BatchOutcome::Retry { retry_after: Some(d), .. } if d == Duration::from_secs(42))
    );
}

#[tokio::test]
async fn a_redirect_is_a_failed_delivery_and_is_never_followed() {
    let (body, sent, _) = batch(1);
    let mut r = canned(302, "");
    r.headers
        .push(("location".into(), "http://127.0.0.1:1/elsewhere".into()));
    let f = fake(VecDeque::from([r])).await;
    let out = client(f.port).post_batch(body, &sent).await.unwrap();
    assert_eq!(out, BatchOutcome::Pause(PauseReason::RedirectRefused));
    assert_eq!(f.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_slow_server_times_out_and_backs_off() {
    let (body, sent, _) = batch(1);
    let mut r = canned(200, "{}");
    r.delay = Duration::from_secs(5);
    let f = fake(VecDeque::from([r])).await;
    let out = client(f.port).post_batch(body, &sent).await.unwrap();
    assert!(
        matches!(
            out,
            BatchOutcome::Retry {
                reason: RetryReason::Timeout,
                ..
            }
        ),
        "{out:?}"
    );
}

#[tokio::test]
async fn a_closed_port_is_network_unreachable_not_a_pause() {
    let (body, sent, _) = batch(1);
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    };
    let out = client(port).post_batch(body, &sent).await.unwrap();
    assert!(
        matches!(
            out,
            BatchOutcome::Retry {
                reason: RetryReason::NetworkUnreachable,
                ..
            }
        ),
        "{out:?}"
    );
}

#[tokio::test]
async fn an_oversize_request_is_refused_before_anything_is_sent() {
    let f = fake(VecDeque::from([canned(200, "{}")])).await;
    let sent = SentBatch {
        batch_id: Uuid::nil().to_string(),
        record_count: 1,
    };
    let big = vec![b'x'; 512 * 1024 + 1];
    let err = client(f.port).post_batch(big, &sent).await.unwrap_err();
    assert_eq!(err, ClientError::RequestTooLarge);
    assert!(f.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_oversize_response_pauses_instead_of_buffering_it() {
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(200, &"x".repeat(300 * 1024))])).await;
    let out = client(f.port).post_batch(body, &sent).await.unwrap();
    assert_eq!(
        out,
        BatchOutcome::Pause(PauseReason::UnexpectedResponse("response_too_large".into()))
    );
}

#[tokio::test]
async fn a_mismatched_200_never_acks() {
    let (body, sent, _) = batch(2);
    let f = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted"]),
    )]))
    .await;
    let out = client(f.port).post_batch(body, &sent).await.unwrap();
    assert!(matches!(
        out,
        BatchOutcome::Pause(PauseReason::UnexpectedResponse(_))
    ));
}

fn strict_client(url: &str, allow_private: bool) -> SyncClient {
    let mut cfg = ClientConfig::new(
        Endpoint::parse(url, false).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_private_network = allow_private;
    cfg.request_timeout = Duration::from_millis(300);
    cfg.connect_timeout = Duration::from_millis(300);
    SyncClient::new(cfg).unwrap()
}

#[tokio::test]
async fn literal_denied_addresses_are_refused_without_any_connection() {
    let (body, sent, _) = batch(1);
    for url in [
        "https://127.0.0.1:9",
        "https://[::1]:9",
        "https://169.254.169.254",
        "https://[fe80::1]",
        "https://0.0.0.0",
        "https://[::ffff:169.254.169.254]",
        "https://[64:ff9b::a9fe:a9fe]",
        "https://224.0.0.1",
        "https://10.0.0.1",
        "https://192.168.1.1",
        "https://100.64.0.1",
    ] {
        let out = strict_client(url, false)
            .post_batch(body.clone(), &sent)
            .await
            .unwrap();
        assert_eq!(
            out,
            BatchOutcome::Pause(PauseReason::DestinationRefused),
            "{url}"
        );
    }
}

#[tokio::test]
async fn allow_private_network_never_lifts_link_local_or_metadata() {
    let (body, sent, _) = batch(1);
    for url in [
        "https://169.254.169.254",
        "https://[fe80::1]",
        "https://127.0.0.1",
    ] {
        let out = strict_client(url, true)
            .post_batch(body.clone(), &sent)
            .await
            .unwrap();
        assert_eq!(
            out,
            BatchOutcome::Pause(PauseReason::DestinationRefused),
            "{url}"
        );
    }
}

#[tokio::test]
async fn a_name_that_resolves_to_loopback_is_refused_at_connect() {
    // `localhost` resolves to loopback; with the dev flag off the resolver
    // refuses the answer, so no connection is made.
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(200, "{}")])).await;
    let out = strict_client(&format!("https://localhost:{}", f.port), false)
        .post_batch(body, &sent)
        .await
        .unwrap();
    assert_eq!(out, BatchOutcome::Pause(PauseReason::DestinationRefused));
    assert!(f.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn proxy_environment_variables_are_ignored() {
    // Every proxy variable points at a second fake. The request must go
    // straight to the real destination; the "proxy" must see nothing.
    let (body, sent, _) = batch(1);
    let target = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted"]),
    )]))
    .await;
    let proxy = fake(VecDeque::from([canned(200, "{}")])).await;
    for k in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        std::env::set_var(k, format!("http://127.0.0.1:{}", proxy.port));
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");
    let out = client(target.port).post_batch(body, &sent).await.unwrap();
    assert!(matches!(out, BatchOutcome::Results(_)), "{out:?}");
    assert_eq!(target.seen.lock().unwrap().len(), 1);
    assert!(proxy.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn no_outcome_or_error_contains_the_credential() {
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(
        401,
        &format!(r#"{{"detail":"{TOKEN}"}}"#),
    )]))
    .await;
    let c = client(f.port);
    let out = c.post_batch(body, &sent).await.unwrap();
    let texts = [format!("{out:?}"), format!("{c:?}")];
    for t in texts {
        assert!(!t.contains(TOKEN), "{t}");
    }
    let too_big = c.post_batch(vec![0; 600 * 1024], &sent).await.unwrap_err();
    assert!(!format!("{too_big} {too_big:?}").contains(TOKEN));
}

fn sent_one() -> (Vec<u8>, SentBatch) {
    let (body, sent, _) = batch(1);
    (body, sent)
}

#[test]
fn the_blocking_client_refuses_a_denied_literal_without_a_runtime_of_its_own_caller() {
    let (body, sent) = sent_one();
    let cfg = ClientConfig::new(
        Endpoint::parse("https://169.254.169.254", false).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    let c = BlockingSyncClient::new(cfg).unwrap();
    assert_eq!(
        c.post_batch(body, &sent).unwrap(),
        BatchOutcome::Pause(PauseReason::DestinationRefused)
    );
}

#[test]
fn the_blocking_client_reports_a_closed_port_as_network_unreachable() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut cfg = ClientConfig::new(
        Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_loopback_dev = true;
    cfg.connect_timeout = Duration::from_millis(300);
    cfg.request_timeout = Duration::from_millis(300);
    let c = BlockingSyncClient::new(cfg).unwrap();
    let (body, sent) = sent_one();
    assert!(matches!(
        c.post_batch(body, &sent).unwrap(),
        BatchOutcome::Retry {
            reason: RetryReason::NetworkUnreachable,
            ..
        }
    ));
}
