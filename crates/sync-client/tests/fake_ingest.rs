//! The client against an in-process fake ingest server on loopback. No
//! external network: the only socket is a `127.0.0.1` listener.

mod common;

use std::collections::VecDeque;
use std::time::Duration;

use common::{batch, canned, client, fake, ok_body, TOKEN};
use libra_governor_sync_client::{
    BatchOutcome, BlockingSyncClient, ClientConfig, ClientError, Credential, Endpoint, PauseReason,
    RecordStatus, RetryReason, SentBatch, SyncClient,
};
use tokio::net::TcpListener;
use uuid::Uuid;

type Check = Box<dyn Fn(&BatchOutcome) -> bool>;
type Case = (u16, &'static str, Check);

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
            Box::new(|o: &BatchOutcome| matches!(o, BatchOutcome::BatchConflict)),
        ),
        (
            401,
            r#"{"detail":"not_authenticated"}"#,
            Box::new(|o: &BatchOutcome| {
                matches!(o, BatchOutcome::Pause(PauseReason::CredentialRejected))
            }),
        ),
        (
            403,
            r#"{"detail":"installation_mismatch"}"#,
            Box::new(|o: &BatchOutcome| {
                matches!(o, BatchOutcome::Pause(PauseReason::InstallationMismatch))
            }),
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
            Box::new(|o: &BatchOutcome| {
                matches!(o, BatchOutcome::Pause(PauseReason::FieldSetDigestRejected))
            }),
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
            Box::new(|o: &BatchOutcome| {
                matches!(o, BatchOutcome::Pause(PauseReason::UnexpectedResponse(_)))
            }),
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
    // The server answers after 4 s; the client gives up after 1 s.
    r.delay = Duration::from_secs(4);
    let f = fake(VecDeque::from([r])).await;
    let mut cfg = ClientConfig::new(
        Endpoint::parse(&format!("http://127.0.0.1:{}", f.port), true).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_loopback_dev = true;
    cfg.request_timeout = Duration::from_secs(1);
    let out = SyncClient::new(cfg)
        .unwrap()
        .post_batch(body, &sent)
        .await
        .unwrap();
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
    cfg.request_timeout = Duration::from_secs(10);
    cfg.connect_timeout = Duration::from_secs(5);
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
    cfg.connect_timeout = Duration::from_secs(5);
    cfg.request_timeout = Duration::from_secs(10);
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
