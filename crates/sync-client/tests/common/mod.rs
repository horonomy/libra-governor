//! Shared by the sync-client integration tests: a hand-rolled fake ingest
//! server on loopback (the only socket is a `127.0.0.1` listener) and batch
//! builders. Each test binary uses a subset, hence the allow.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libra_governor_sync_client::{
    build_batch, ClientConfig, Credential, Endpoint, EnvelopeInput, SentBatch, SyncClient,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

pub const TOKEN: &str = "tok-9f8e7d6c5b4a-never-log-me";

#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub struct Canned {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub delay: Duration,
}

pub fn canned(status: u16, body: &str) -> Canned {
    Canned {
        status,
        headers: vec![],
        body: body.as_bytes().to_vec(),
        delay: Duration::ZERO,
    }
}

pub struct Fake {
    pub port: u16,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

/// Serves the queued responses in order (the last one repeats).
pub async fn fake(mut responses: VecDeque<Canned>) -> Fake {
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

pub fn client(port: u16) -> SyncClient {
    let mut cfg = ClientConfig::new(
        Endpoint::parse(&format!("http://127.0.0.1:{port}"), true).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_loopback_dev = true;
    cfg.request_timeout = Duration::from_secs(10);
    cfg.connect_timeout = Duration::from_secs(5);
    SyncClient::new(cfg).unwrap()
}

pub fn batch(n: usize) -> (Vec<u8>, SentBatch, String) {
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

pub fn ok_body(sent: &SentBatch, statuses: &[&str]) -> String {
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
