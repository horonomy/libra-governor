//! Resolve-then-check-then-connect: every request resolves afresh, a changed
//! answer is checked again, a mixed answer is refused whole, and nothing is
//! connected to for a refused answer. A stub lookup stands in for DNS; the
//! only socket is the loopback fake server.

mod common;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{batch, canned, fake, ok_body, TOKEN};
use libra_governor_sync_client::{
    BatchOutcome, ClientConfig, Credential, Endpoint, Lookup, LookupFuture, PauseReason, SyncClient,
};

/// Scripted answers, one per lookup (the last repeats); counts lookups.
struct Stub {
    answers: Mutex<Vec<Vec<SocketAddr>>>,
    calls: AtomicUsize,
}

impl Stub {
    fn new(answers: Vec<Vec<SocketAddr>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers),
            calls: AtomicUsize::new(0),
        })
    }
}

impl Lookup for Stub {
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

fn client_for(port: u16, lookup: Arc<Stub>) -> SyncClient {
    // `localhost` is an accepted loopback dev host; the stub decides what it
    // resolves to, so the test controls every answer.
    let mut cfg = ClientConfig::new(
        Endpoint::parse(&format!("http://localhost:{port}"), true).unwrap(),
        Credential::new(TOKEN).unwrap(),
    );
    cfg.allow_loopback_dev = true;
    SyncClient::new_with_lookup(cfg, lookup).unwrap()
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

#[tokio::test]
async fn every_request_resolves_afresh_and_a_changed_answer_is_refused() {
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted"]),
    )]))
    .await;
    let denied: SocketAddr = "169.254.169.254:0".parse().unwrap();
    let stub = Stub::new(vec![
        vec![loopback(f.port)],
        vec![loopback(f.port)],
        vec![denied],
    ]);
    let c = client_for(f.port, stub.clone());
    for _ in 0..2 {
        let out = c.post_batch(body.clone(), &sent).await.unwrap();
        assert!(matches!(out, BatchOutcome::Results(_)), "{out:?}");
    }
    // The third lookup changed to a metadata address: refused, not connected.
    let out = c.post_batch(body, &sent).await.unwrap();
    assert_eq!(out, BatchOutcome::Pause(PauseReason::DestinationRefused));
    assert_eq!(
        stub.calls.load(Ordering::SeqCst),
        3,
        "one lookup per request"
    );
    assert_eq!(
        f.seen.lock().unwrap().len(),
        2,
        "no connection for the refused answer"
    );
}

#[tokio::test]
async fn a_mixed_good_and_bad_answer_is_refused_whole_and_nothing_connects() {
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted"]),
    )]))
    .await;
    let bad: SocketAddr = "100.100.100.200:0".parse().unwrap();
    let stub = Stub::new(vec![vec![loopback(f.port), bad]]);
    let out = client_for(f.port, stub)
        .post_batch(body, &sent)
        .await
        .unwrap();
    assert_eq!(out, BatchOutcome::Pause(PauseReason::DestinationRefused));
    assert!(f.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_empty_answer_is_refused() {
    let (body, sent, _) = batch(1);
    let f = fake(VecDeque::from([canned(200, "{}")])).await;
    let out = client_for(f.port, Stub::new(vec![vec![]]))
        .post_batch(body, &sent)
        .await
        .unwrap();
    assert_eq!(out, BatchOutcome::Pause(PauseReason::DestinationRefused));
    assert!(f.seen.lock().unwrap().is_empty());
}
