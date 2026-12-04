//! Proxy environment variables must have no effect. This lives in its own
//! test binary (its own process) because it sets process-wide environment
//! variables, which would race any other test in the same process.

mod common;

use std::collections::VecDeque;

use common::{batch, canned, client, fake, ok_body};
use libra_governor_sync_client::BatchOutcome;

const PROXY_VARS: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// Restores the variables on drop, even if an assertion fails.
struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn save() -> Self {
        Self(
            PROXY_VARS
                .iter()
                .map(|k| (*k, std::env::var_os(k)))
                .collect(),
        )
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[tokio::test]
async fn proxy_variables_do_not_redirect_the_request() {
    let (body, sent, _) = batch(1);
    let target = fake(VecDeque::from([canned(
        200,
        &ok_body(&sent, &["accepted"]),
    )]))
    .await;
    // A "proxy" that would answer 500 if the client ever used it: using it
    // would turn the result into a retry and show up in its request log.
    let proxy = fake(VecDeque::from([canned(500, "{}")])).await;
    let _restore = EnvGuard::save();
    let addr = format!("http://127.0.0.1:{}", proxy.port);
    for k in PROXY_VARS {
        // NO_PROXY empty: nothing is excluded, so a proxy-aware client would
        // proxy this loopback request too.
        let value = if k.eq_ignore_ascii_case("no_proxy") {
            ""
        } else {
            addr.as_str()
        };
        std::env::set_var(k, value);
    }
    let out = client(target.port).post_batch(body, &sent).await.unwrap();
    assert!(matches!(out, BatchOutcome::Results(_)), "{out:?}");
    assert_eq!(
        target.seen.lock().unwrap().len(),
        1,
        "the request went direct"
    );
    assert!(
        proxy.seen.lock().unwrap().is_empty(),
        "the proxy was never used"
    );
}
